//! The moves of the open tension set and of the suspect set between two states (plan M2e2, founder decision C): what each batch logs. A move is logged once, by the batch that made it.
//!
//! Founder decision C is D-Z0EMP (refines D-KTW43; with D-TPZ0W and D-V4NZX). The moves are
//! computed on the writer, from the states it publishes and the frames of its own open batch.
//! Index reads on other threads can see an open batch's frames before its seal (a failed seal
//! or a kill removes them), so no reader off the writer thread derives a move, a refusal or a
//! notification from them: the moves come only from here, inside the batch that made them.
use crate::tensions::set::{CarryStep, TensionSet, seeded_pair};
use crate::tensions::{SideRef, Tension, TensionSeverity, TensionStatus, tension_id};
use crate::{RdyError, ReadState, Scope, events};
use imbl::ordmap::DiffItem;
use rdy_graph::Suspect;
use rdy_graph::foreign::ForeignSuspect;
use rdy_model::{BlockId, Hash};
use rdy_store::transition::{
    Author, Cause, Side, SideV1, SuspectMoveV1, SuspectTarget, TensionMoveV1, TransitionsV1, Why,
    foreign_suspect_key, suspect_key,
};
use rdy_store::view::ViewOpKind;
use rdy_store::{StoreReader, kinds};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Whether a batch of `frames` can move the open tensions or the suspects (the closed list):
/// every frame kind except `BLOB_CHUNK`, `BLOB_MANIFEST`, `TAG`, `INTENT`, `ANSWER`, `PLAN`, and
/// a `REF_UPDATE` whose name starts with `inbox/`, `intent/`, `answer/`, `pending/` (O15) or
/// `plan/` (a plan answer changes no block, D-4JMPH), or named `meta/store_features` (the
/// manifest a feature's first use records in its batch) or a remote's history ref (a history
/// completion's batch logs what the older landings move under cause `recheck`, D-GGTYA). A ref
/// update that cannot be read counts as one that moves.
pub(crate) fn can_move(reader: &StoreReader, frames: &[(u8, Hash)]) -> bool {
    frames.iter().any(|(kind, h)| match *kind {
        kinds::BLOB_CHUNK
        | kinds::BLOB_MANIFEST
        | kinds::TAG
        | kinds::INTENT
        | kinds::ANSWER
        | kinds::PLAN => false,
        kinds::REF_UPDATE => reader
            .get_typed::<kinds::RefUpdate>(kinds::REF_UPDATE, h)
            .map_or(true, |r| {
                !(r.name.starts_with("inbox/")
                    || r.name.starts_with("intent/")
                    || r.name.starts_with(rdy_store::ANSWER_REF)
                    || r.name.starts_with(rdy_store::PENDING_REF)
                    || r.name.starts_with(rdy_store::plan::PLAN_REF)
                    // a feature's first use records the manifest in the batch that uses it
                    || r.name == rdy_store::format::REF_STORE_FEATURES
                    || is_history_ref(&r.name))
            }),
        _ => true,
    })
}

/// Whether `name` is a remote's history ref, `meta/sync/<remote>/history`.
fn is_history_ref(name: &str) -> bool {
    name.strip_prefix(rdy_store::sync_state::SYNC_REF)
        .and_then(|rest| rest.strip_suffix("/history"))
        .is_some_and(|remote| rdy_store::sync_state::history_ref(remote) == name)
}

/// The moves between `base` and `next`. `cause`: `None` for a write batch of `frames` (each
/// move takes the batch's cause, by the closed rule), or the cause every move takes (a pack
/// reload, a reopen, a recheck).
pub(crate) fn moves(
    base: &ReadState,
    next: &ReadState,
    frames: &[(u8, Hash)],
    cause: Option<Cause>,
) -> Result<TransitionsV1, RdyError> {
    let bset = base.tensions()?;
    let nset = next.tensions()?;
    let sus = suspect_moves(base, next)?;
    moves_of(base, &bset, next, &nset, &sus, frames, cause, false)
        .map(|rec| rec.expect("the moves between two whole sets are always known"))
}

/// The moves between `base` and `next`, whose sets are `bset` and `nset` and whose suspect
/// moves are `sus` (see [`moves`]). With `partial`, the two sets hold only the tensions around
/// a step (`seeded_pair`): `None` when a dismissal moved, which reaches tensions away from it.
#[allow(clippy::too_many_arguments)]
fn moves_of(
    base: &ReadState,
    bset: &TensionSet,
    next: &ReadState,
    nset: &TensionSet,
    sus: &SuspectSets,
    frames: &[(u8, Hash)],
    cause: Option<Cause>,
    partial: bool,
) -> Result<Option<TransitionsV1>, RdyError> {
    let reader = next.reader();
    let Some((resolved, opened)) = tension_moves(base, bset, next, nset, partial) else {
        return Ok(None);
    };
    let (gone, new) = sus;
    if resolved.is_empty() && opened.is_empty() && gone.is_empty() && new.is_empty() {
        return Ok(Some(empty()));
    }
    let (rekey_to, rekey_from) = rekeys(&resolved, &opened);
    let batch = match cause {
        Some(c) => why(c, None),
        None => batch_why(reader, frames)?,
    };
    let mut rec = empty();
    for t in &resolved {
        let w = match (cause, nset.get(&t.id).map(|t| next.tension_status(t))) {
            // a write batch's tension that stays in the set and becomes dismissed
            (None, Some(TensionStatus::Dismissed(review))) => {
                let p = reader.review(&review)?.provenance;
                Why {
                    cause: Cause::Dismissed,
                    id: Some(review),
                    actor: Some(p.actor),
                    run: p.run,
                }
            }
            _ => batch.clone(),
        };
        rec.resolved.push(TensionMoveV1 {
            tension: t.id,
            kind: t.kind.name().to_string(),
            severity: t.severity.to_string(),
            sides: sides(base, bset, t)?,
            rekey: rekey_to.get(&t.id).copied(),
            why: w,
        });
    }
    for t in &opened {
        rec.opened.push(TensionMoveV1 {
            tension: t.id,
            kind: t.kind.name().to_string(),
            severity: t.severity.to_string(),
            sides: sides(next, nset, t)?,
            rekey: rekey_from.get(&t.id).copied(),
            why: batch.clone(),
        });
    }
    for s in gone.values() {
        rec.gone.push(suspect_move(base, bset, s, batch.clone())?);
    }
    for s in new.values() {
        rec.new.push(suspect_move(next, nset, s, batch.clone())?);
    }
    rec.at_ms = at_ms(reader, next, frames);
    Ok(Some(rec))
}

/// The moves between the open sets the log folds to (the store's open-move tables) and `next`:
/// what a batch logs when nothing was logged since open. A move that `moves(prev, next, frames,
/// cause)` also holds (the batch's own: `cause` is `None` for a write batch of `frames`, else
/// the cause of a batch that moves nothing itself, such as a pack reload) takes its cause and
/// its re-key. Every other move was made while no rdy ran and takes `reopened`. Those moves
/// re-key by the second rule of `rekeys`: an opening and a resolution with the same kind and
/// items under the other severity (a pack or rdy change of severity). The first rule (same
/// vkey) needs the resolved tension's vkey, which no record holds; only a write re-keys by it
/// (a landing, a repin, a tracking-field edit), and a write's moves are its batch's own. A
/// resolution read from the tables takes its kind, severity, sides and writers from the record
/// that opened it.
pub(crate) fn reconcile_moves(
    next: &ReadState,
    prev: Option<&ReadState>,
    frames: &[(u8, Hash)],
    cause: Option<Cause>,
) -> Result<TransitionsV1, RdyError> {
    let reader = next.reader();
    let table_t: BTreeMap<Hash, Hash> = reader.open_tensions()?.into_iter().collect();
    let table_s: BTreeMap<Hash, Hash> = reader.open_suspects()?.into_iter().collect();
    let nset = next.tensions()?;
    let next_open: BTreeMap<Hash, &Arc<Tension>> = nset
        .iter()
        .filter(|t| is_open(next, t))
        .map(|t| (t.id, t))
        .collect();
    let next_sus = canon_suspects(next)?;
    let opening: Vec<&Arc<Tension>> = next_open
        .iter()
        .filter(|(id, _)| !table_t.contains_key(id))
        .map(|(_, t)| *t)
        .collect();
    let resolving: Vec<(Hash, Hash)> = table_t
        .iter()
        .filter(|(id, _)| !next_open.contains_key(id))
        .map(|(id, rec)| (*id, *rec))
        .collect();
    let new: Vec<(Hash, &AnySuspect)> = next_sus
        .iter()
        .filter(|(k, _)| !table_s.contains_key(k))
        .map(|(k, s)| (*k, s))
        .collect();
    let gone: Vec<(Hash, Hash)> = table_s
        .iter()
        .filter(|(k, _)| !next_sus.contains_key(k))
        .map(|(k, rec)| (*k, *rec))
        .collect();
    if opening.is_empty() && resolving.is_empty() && new.is_empty() && gone.is_empty() {
        return Ok(empty());
    }
    // the moves the batch itself made, with their causes and re-keys
    let made = match prev {
        Some(p) => Some(moves(p, next, frames, cause)?),
        None => None,
    };
    let f = Fold {
        resolving,
        opening,
        gone,
        new,
    };
    fold(next, &nset, f, made.as_ref(), frames)
}

/// The sets of a step, the state before's and the next state's, and whether they hold only
/// the tensions around the step.
type StepSets = (Arc<TensionSet>, Arc<TensionSet>, bool);

/// D-77GYQ: the moves of the first batch after open when the transition baseline holds, so the
/// store's open-move tables are `prev`'s open sets as a full build gives them: the moves
/// `reconcile_moves(next, Some(prev), frames, cause)` gives, found around `step` alone. With the
/// tables equal to `prev`'s open sets, every move of `next` against them is the batch's own:
/// the moves between `prev` and `next`, computed as a later batch computes them (the sets of
/// `seeded_pair`, or `prev`'s whole set when a read built it, which `next`'s carries), then
/// folded against the tables as `reconcile_moves` folds them, so each resolution takes its
/// record's entry and the re-keys pair the same way. `Ok(None)` when they cannot be found so:
/// the step does not carry, a dismissal moved, or the tables do not hold `prev`'s side of
/// every move (they then hold no full build's sets either). The caller then builds in full.
pub(crate) fn baseline_moves(
    prev: &ReadState,
    next: &ReadState,
    frames: &[(u8, Hash)],
    cause: Option<Cause>,
    step: &CarryStep,
    landed: bool,
    fresh: &dyn Fn(&TensionSet) -> bool,
) -> Result<Option<TransitionsV1>, RdyError> {
    // the sets of the step: none when the next state keeps the state before's unbuilt set
    let sets: Option<StepSets> = match prev.tensions_without_build() {
        Some(b) => match next.tensions_without_build() {
            Some(n) => Some((b, n, false)),
            None => return Ok(None),
        },
        None => match step {
            CarryStep::Same
                if Arc::ptr_eq(&prev.tensions, &next.tensions)
                    && Arc::ptr_eq(&prev.dismissals, &next.dismissals) =>
            {
                None
            }
            CarryStep::Same => return Ok(None),
            _ => match seeded_pair(prev, next, step, landed, fresh)? {
                Some((p, n)) => Some((Arc::new(p), Arc::new(n), true)),
                None => return Ok(None),
            },
        },
    };
    let sus = suspect_moves(prev, next)?;
    let made = match &sets {
        Some((b, n, partial)) => match moves_of(prev, b, next, n, &sus, frames, cause, *partial)? {
            Some(m) => m,
            None => return Ok(None),
        },
        // one set: only the suspects could move, and with the same canon, pack and cut none does
        None if sus.0.is_empty() && sus.1.is_empty() => empty(),
        None => return Ok(None),
    };
    let Some((_, nset, _)) = sets.as_ref().filter(|_| !made.is_empty()) else {
        return Ok(Some(empty()));
    };
    let reader = next.reader();
    let table_t: BTreeMap<Hash, Hash> = reader.open_tensions()?.into_iter().collect();
    let table_s: BTreeMap<Hash, Hash> = reader.open_suspects()?.into_iter().collect();
    // the tables hold the state before's side of every move and none of the next state's
    let mut resolving = Vec::with_capacity(made.resolved.len());
    for m in &made.resolved {
        match table_t.get(&m.tension) {
            Some(r) => resolving.push((m.tension, *r)),
            None => return Ok(None),
        }
    }
    let mut gone = Vec::with_capacity(made.gone.len());
    for m in &made.gone {
        let key = m.key();
        match table_s.get(&key) {
            Some(r) => gone.push((key, *r)),
            None => return Ok(None),
        }
    }
    if made.opened.iter().any(|m| table_t.contains_key(&m.tension))
        || made.new.iter().any(|m| table_s.contains_key(&m.key()))
    {
        return Ok(None);
    }
    let mut opening = Vec::with_capacity(made.opened.len());
    for m in &made.opened {
        match nset.get(&m.tension) {
            Some(t) => opening.push(t),
            None => return Ok(None),
        }
    }
    let new: Vec<(Hash, &AnySuspect)> = sus.1.iter().map(|(k, s)| (*k, s)).collect();
    let f = Fold {
        resolving,
        opening,
        gone,
        new,
    };
    fold(next, nset, f, Some(&made), frames).map(Some)
}

/// The moves a reconcile folds: the tensions it resolves (each with the record that opened it)
/// and opens, and the suspects it makes gone (each with the record that made it new) and new,
/// each list in id or key order.
struct Fold<'a> {
    resolving: Vec<(Hash, Hash)>,
    opening: Vec<&'a Arc<Tension>>,
    gone: Vec<(Hash, Hash)>,
    new: Vec<(Hash, &'a AnySuspect)>,
}

/// The record of the moves `f` against the open-move tables, `next` (whose set is `nset`)
/// holding the open side: a move that `made` (the batch's own moves) holds takes its cause and
/// its re-key; every other takes `reopened` and re-keys by the second rule of `rekeys` (see
/// [`reconcile_moves`]).
fn fold(
    next: &ReadState,
    nset: &TensionSet,
    f: Fold<'_>,
    made: Option<&TransitionsV1>,
    frames: &[(u8, Hash)],
) -> Result<TransitionsV1, RdyError> {
    let reader = next.reader();
    let made_t = |list: fn(&TransitionsV1) -> &Vec<TensionMoveV1>, id: &Hash| {
        made.and_then(|m| list(m).iter().find(|t| t.tension == *id).cloned())
    };
    let made_s = |list: fn(&TransitionsV1) -> &Vec<SuspectMoveV1>, key: &Hash| {
        made.and_then(|m| list(m).iter().find(|s| s.key() == *key).cloned())
    };
    // a move the batch did not make was made while no rdy ran
    let other = why(Cause::Reopened, None);
    let opening_set: BTreeSet<Hash> = f.opening.iter().map(|t| t.id).collect();
    let resolving_set: BTreeSet<Hash> = f.resolving.iter().map(|(id, _)| *id).collect();
    // the re-keys: the batch's own first, then the second rule of `rekeys` for the rest
    let mut rekey_to: BTreeMap<Hash, Hash> = BTreeMap::new();
    let mut rekey_from: BTreeMap<Hash, Hash> = BTreeMap::new();
    let mut pair = |o: Hash, n: Hash| {
        if !rekey_to.contains_key(&o) && !rekey_from.contains_key(&n) {
            rekey_to.insert(o, n);
            rekey_from.insert(n, o);
        }
    };
    for (id, _) in &f.resolving {
        if let Some(n) = made_t(|m| &m.resolved, id).and_then(|m| m.rekey)
            && opening_set.contains(&n)
        {
            pair(*id, n);
        }
    }
    for t in &f.opening {
        if let Some(o) = made_t(|m| &m.opened, &t.id).and_then(|m| m.rekey)
            && resolving_set.contains(&o)
        {
            pair(o, t.id);
        }
    }
    for t in &f.opening {
        let o = tension_id(t.kind, other_severity(t.severity), &t.involved);
        if resolving_set.contains(&o) {
            pair(o, t.id);
        }
    }
    let mut records: BTreeMap<Hash, TransitionsV1> = BTreeMap::new();
    let mut record = |h: Hash| -> Result<TransitionsV1, RdyError> {
        if let Some(r) = records.get(&h) {
            return Ok(r.clone());
        }
        // the wire type reads a record of any encoding (a cited target takes encoding 1)
        let r: TransitionsV1 = reader.get_typed(kinds::TRANSITION, &h)?;
        records.insert(h, r.clone());
        Ok(r)
    };
    let mut rec = empty();
    for (id, opened_by) in &f.resolving {
        let opened = record(*opened_by)?
            .opened
            .into_iter()
            .find(|t| t.tension == *id)
            .ok_or_else(|| unknown_move(*opened_by, &format!("tension {id}")))?;
        let why = made_t(|m| &m.resolved, id).map_or_else(|| other.clone(), |m| m.why);
        rec.resolved.push(TensionMoveV1 {
            rekey: rekey_to.get(id).copied(),
            why,
            ..opened
        });
    }
    for t in &f.opening {
        let why = made_t(|m| &m.opened, &t.id).map_or_else(|| other.clone(), |m| m.why);
        rec.opened.push(TensionMoveV1 {
            tension: t.id,
            kind: t.kind.name().to_string(),
            severity: t.severity.to_string(),
            sides: sides(next, nset, t)?,
            rekey: rekey_from.get(&t.id).copied(),
            why,
        });
    }
    for (key, made_by) in &f.gone {
        let new = record(*made_by)?
            .new
            .into_iter()
            .find(|s| s.key() == *key)
            .ok_or_else(|| unknown_move(*made_by, &format!("suspect {key}")))?;
        let why = made_s(|m| &m.gone, key).map_or_else(|| other.clone(), |m| m.why);
        rec.gone.push(SuspectMoveV1 { why, ..new });
    }
    for (key, s) in &f.new {
        let why = made_s(|m| &m.new, key).map_or_else(|| other.clone(), |m| m.why);
        rec.new.push(suspect_move(next, nset, s, why)?);
    }
    rec.at_ms = at_ms(reader, next, frames);
    Ok(rec)
}

/// The number of moves in `rec`.
pub(crate) fn count(rec: &TransitionsV1) -> usize {
    rec.count()
}

fn empty() -> TransitionsV1 {
    TransitionsV1 {
        at_ms: 0,
        resolved: vec![],
        opened: vec![],
        gone: vec![],
        new: vec![],
    }
}

/// A record in the open-move tables that does not hold the move the tables say it made.
fn unknown_move(record: Hash, what: &str) -> RdyError {
    rdy_store::StoreError::Decode(format!(
        "transition record {record} does not hold the move of {what} that the index names; run rdy reindex"
    ))
    .into()
}

fn why(cause: Cause, id: Option<Hash>) -> Why {
    Why {
        cause,
        id,
        actor: None,
        run: None,
    }
}

/// Whether `t` is in the open tension set of `st`: event-derived and not dismissed.
fn is_open(st: &ReadState, t: &Tension) -> bool {
    !t.read_time && st.tension_status(t) == TensionStatus::Open
}

/// The tensions a step resolved and those it opened, each by id.
type TensionMoves = (Vec<Arc<Tension>>, Vec<Arc<Tension>>);

/// The tensions that `next` opened and the ones it resolved against `base`, each by id: the
/// candidates of `TensionSet::diff`, plus every id in both sets whose tension differs (a pack
/// reload that changes a type's tracking fields keeps the id and moves the vkey, so a
/// dismissal bound to the old vkey lapses), plus every tension whose vkey's dismissal differs.
/// With `partial` (sets that hold only the tensions around a step), `None` when a dismissal
/// moved: its tensions may lie away from the step.
fn tension_moves(
    base: &ReadState,
    bset: &TensionSet,
    next: &ReadState,
    nset: &TensionSet,
    partial: bool,
) -> Option<TensionMoves> {
    let mut ids: BTreeSet<Hash> = bset
        .changed(nset)
        .into_iter()
        .filter_map(|(b, n)| b.or(n).map(|t| t.id))
        .collect();
    if !Arc::ptr_eq(&base.dismissals, &next.dismissals) {
        let vkeys: BTreeSet<Hash> = base
            .dismissals
            .diff(&next.dismissals)
            .map(|item| match item {
                DiffItem::Add(k, _) | DiffItem::Remove(k, _) => *k,
                DiffItem::Update { new: (k, _), .. } => *k,
            })
            .collect();
        if !vkeys.is_empty() {
            if partial {
                return None;
            }
            ids.extend(
                bset.iter()
                    .chain(nset.iter())
                    .filter(|t| vkeys.contains(&t.vkey))
                    .map(|t| t.id),
            );
        }
    }
    let mut out_resolved = vec![];
    let mut out_opened = vec![];
    for id in ids {
        let b = bset.get(&id).filter(|t| is_open(base, t));
        let n = nset.get(&id).filter(|t| is_open(next, t));
        match (b, n) {
            (Some(t), None) => out_resolved.push(Arc::clone(t)),
            (None, Some(t)) => out_opened.push(Arc::clone(t)),
            _ => {}
        }
    }
    Some((out_resolved, out_opened))
}

/// The re-keys among `resolved` and `opened` (both by id): first, per vkey, the resolved and
/// the opened tensions paired in id order; then a resolved tension and an opened one with the
/// same items under the other severity (an acceptance). Returns (resolved -> opened,
/// opened -> resolved).
fn rekeys(
    resolved: &[Arc<Tension>],
    opened: &[Arc<Tension>],
) -> (BTreeMap<Hash, Hash>, BTreeMap<Hash, Hash>) {
    let mut by_vkey: BTreeMap<Hash, Vec<Hash>> = BTreeMap::new();
    for t in opened {
        by_vkey.entry(t.vkey).or_default().push(t.id);
    }
    let mut to: BTreeMap<Hash, Hash> = BTreeMap::new();
    let mut from: BTreeMap<Hash, Hash> = BTreeMap::new();
    let mut taken: BTreeMap<Hash, usize> = BTreeMap::new();
    for t in resolved {
        let n = taken.entry(t.vkey).or_default();
        if let Some(o) = by_vkey.get(&t.vkey).and_then(|ids| ids.get(*n)) {
            to.insert(t.id, *o);
            from.insert(*o, t.id);
            *n += 1;
        }
    }
    let opened_ids: BTreeSet<Hash> = opened.iter().map(|t| t.id).collect();
    for t in resolved {
        if to.contains_key(&t.id) {
            continue;
        }
        let o = tension_id(t.kind, other_severity(t.severity), &t.involved);
        if opened_ids.contains(&o) && !from.contains_key(&o) {
            to.insert(t.id, o);
            from.insert(o, t.id);
        }
    }
    (to, from)
}

/// The other severity: what the second re-key rule pairs across.
fn other_severity(s: TensionSeverity) -> TensionSeverity {
    match s {
        TensionSeverity::Blocking => TensionSeverity::Advisory,
        TensionSeverity::Advisory => TensionSeverity::Blocking,
    }
}

/// One open suspect of canon: on a local target, or on a cited one (repo links, D-Y49PX).
#[derive(Clone, Debug)]
enum AnySuspect {
    Local(Suspect),
    Foreign(ForeignSuspect),
}

impl AnySuspect {
    fn block(&self) -> &BlockId {
        match self {
            AnySuspect::Local(s) => &s.block,
            AnySuspect::Foreign(s) => &s.block,
        }
    }

    /// Its identity: the released `suspect_key` of a local suspect, `foreign_suspect_key` of a
    /// cited one.
    fn key(&self) -> Hash {
        match self {
            AnySuspect::Local(s) => suspect_key(&s.block, &s.target, &s.reason),
            AnySuspect::Foreign(s) => foreign_suspect_key(&s.block, &s.target, &s.reason),
        }
    }
}

type SuspectSets = (BTreeMap<Hash, AnySuspect>, BTreeMap<Hash, AnySuspect>);

/// The suspects `next` made gone and new against `base`, each by key: the local ones
/// ([`local_suspect_moves`]) and the ones on cited blocks ([`foreign_suspect_moves`]).
fn suspect_moves(base: &ReadState, next: &ReadState) -> Result<SuspectSets, RdyError> {
    let (mut gone, mut new) = local_suspect_moves(base, next)?;
    foreign_suspect_moves(base, next, &mut gone, &mut new)?;
    Ok((gone, new))
}

/// The local suspects `next` made gone and new against `base`, each by key. The suspects are
/// canon's (task-15 ruling: in canon, a stale citation is a suspect; an in-flight citer of a
/// changed premise is a premise shift tension), so a batch that cannot change canon moves
/// none: same canon head, same pack. With the same pack, only the blocks whose suspects can
/// differ are compared (`Graph::suspect_candidates`); a new pack can change the
/// presentational trait or the tracking fields without changing a block, so then the whole
/// sets are compared.
fn local_suspect_moves(base: &ReadState, next: &ReadState) -> Result<SuspectSets, RdyError> {
    let mut gone = BTreeMap::new();
    let mut new = BTreeMap::new();
    let same_pack = Arc::ptr_eq(&base.pack, &next.pack);
    if same_pack && base.canon_head == next.canon_head {
        return Ok((gone, new));
    }
    if !same_pack {
        let mut after = local_canon_suspects(next)?;
        for (k, s) in local_canon_suspects(base)? {
            if after.remove(&k).is_none() {
                gone.insert(k, s);
            }
        }
        return Ok((gone, after));
    }
    let bg = base.graph(&Scope::Canon)?;
    let ng = next.graph(&Scope::Canon)?;
    if Arc::ptr_eq(&bg, &ng) {
        return Ok((gone, new));
    }
    let candidates = ng.suspect_candidates(&bg);
    if candidates.is_empty() {
        return Ok((gone, new));
    }
    let bm = base.materialized(&Scope::Canon)?;
    let nm = next.materialized(&Scope::Canon)?;
    for b in &candidates {
        let before = keyed(base, &bm, bg.suspects_of(b));
        let mut after = keyed(next, &nm, ng.suspects_of(b));
        for (k, s) in before {
            if after.remove(&k).is_none() {
                gone.insert(k, s);
            }
        }
        new.extend(after);
    }
    Ok((gone, new))
}

/// Adds to `gone` and `new` the suspects on cited blocks that `next` made gone and new against
/// `base` (repo links, D-Y49PX). They read canon's foreign pins and the foreign cut, so a batch
/// that changes neither (same canon head, same pack, same foreign cut) moves none; else the
/// two sets are compared whole. A delivery moves no pin: its moves come from the cut.
fn foreign_suspect_moves(
    base: &ReadState,
    next: &ReadState,
    gone: &mut BTreeMap<Hash, AnySuspect>,
    new: &mut BTreeMap<Hash, AnySuspect>,
) -> Result<(), RdyError> {
    let same_cut = Arc::ptr_eq(base.foreign()?, next.foreign()?);
    if same_cut && Arc::ptr_eq(&base.pack, &next.pack) && base.canon_head == next.canon_head {
        return Ok(());
    }
    let mut after = foreign_canon_suspects(next)?;
    for (k, s) in foreign_canon_suspects(base)? {
        if after.remove(&k).is_none() {
            gone.insert(k, s);
        }
    }
    new.extend(after);
    Ok(())
}

/// The open suspects of `st`: canon's local ones (without those of a presentational source)
/// and its suspects on cited blocks, by key.
fn canon_suspects(st: &ReadState) -> Result<BTreeMap<Hash, AnySuspect>, RdyError> {
    let mut out = local_canon_suspects(st)?;
    out.extend(foreign_canon_suspects(st)?);
    Ok(out)
}

/// The local open suspects of `st`: canon's, without those of a presentational source, by key.
fn local_canon_suspects(st: &ReadState) -> Result<BTreeMap<Hash, AnySuspect>, RdyError> {
    Ok(st
        .suspects(&Scope::Canon)?
        .into_iter()
        .map(|s| {
            (
                suspect_key(&s.block, &s.target, &s.reason),
                AnySuspect::Local(s),
            )
        })
        .collect())
}

/// Canon's suspects on cited blocks in `st`, by key.
fn foreign_canon_suspects(st: &ReadState) -> Result<BTreeMap<Hash, AnySuspect>, RdyError> {
    Ok(st
        .foreign_suspects(&Scope::Canon)?
        .into_iter()
        .map(AnySuspect::Foreign)
        .map(|s| (s.key(), s))
        .collect())
}

/// `list` (suspects of `st`'s canon, materialized as `m`) without those of a presentational
/// source, by key.
fn keyed(
    st: &ReadState,
    m: &crate::Materialized,
    list: Vec<Suspect>,
) -> BTreeMap<Hash, AnySuspect> {
    list.into_iter()
        .filter(|s| !st.is_presentational_source(m, s))
        .map(|s| {
            (
                suspect_key(&s.block, &s.target, &s.reason),
                AnySuspect::Local(s),
            )
        })
        .collect()
}

/// A suspect move of `s` in `st` (the state that holds it): its writers are the authors of
/// the live in-flight writes on its block there, sorted and distinct.
fn suspect_move(
    st: &ReadState,
    set: &TensionSet,
    s: &AnySuspect,
    why: Why,
) -> Result<SuspectMoveV1, RdyError> {
    let mut writers = BTreeSet::new();
    for w in set.writes().all_on(s.block()) {
        if w.live {
            let (actor, run) = author(st, set, &w.change)?;
            writers.insert(Author { actor, run });
        }
    }
    let (block, target, reason) = match s {
        AnySuspect::Local(s) => (&s.block, SuspectTarget::Local(s.target.clone()), &s.reason),
        AnySuspect::Foreign(s) => (
            &s.block,
            SuspectTarget::Foreign(s.target.clone()),
            &s.reason,
        ),
    };
    Ok(SuspectMoveV1 {
        block: block.clone(),
        target,
        reason: reason.clone(),
        writers: writers.into_iter().collect(),
        why,
    })
}

/// The actor and run of in-flight change `c`: its facts in `set`, else its stored provenance.
fn author(
    st: &ReadState,
    set: &TensionSet,
    c: &Hash,
) -> Result<(String, Option<String>), RdyError> {
    Ok(match set.writes().change(c) {
        Some(f) => (f.actor.clone(), f.run.clone()),
        None => {
            let p = st.reader().change(c)?.provenance;
            (p.actor, p.run)
        }
    })
}

/// The sides of `t` as a move records them, with the authors `st` (the state that holds it)
/// gives its changes. A foreign side records the cited repo and the FOREIGN entry: delivery
/// provenance, with no local actor or landing (repo links, D-Y49PX). A move with one takes
/// TRANSITION encoding 1.
fn sides(st: &ReadState, set: &TensionSet, t: &Tension) -> Result<Vec<SideV1>, RdyError> {
    t.sides
        .iter()
        .map(|s| {
            if let SideRef::Foreign { repo, entry } = s {
                return Ok(SideV1::Foreign {
                    repo: *repo,
                    entry: *entry,
                });
            }
            Ok(SideV1::Local(match s {
                SideRef::Change(c) => {
                    let (actor, run) = author(st, set, c)?;
                    Side {
                        change: Some(*c),
                        actor: Some(actor),
                        run,
                        landing: None,
                    }
                }
                SideRef::Canon { landing } => Side {
                    change: None,
                    actor: None,
                    run: None,
                    landing: *landing,
                },
                // an intent side is read-time only, never in the open set; a foreign side was
                // recorded above
                SideRef::Intent { .. } | SideRef::Foreign { .. } => Side {
                    change: None,
                    actor: None,
                    run: None,
                    landing: None,
                },
            }))
        })
        .collect()
}

/// What a write batch of `frames` did, as its moves' cause (closed, first match wins): a
/// delivery or revocation of a repo link (its FOREIGN entry; D-Y49PX); a landing; a commit; a
/// review; an alternative set version; another view op; else written.
fn batch_why(reader: &StoreReader, frames: &[(u8, Hash)]) -> Result<Why, RdyError> {
    let first = |kind: u8| frames.iter().find(|(k, _)| *k == kind).map(|(_, h)| *h);
    if let Some(h) = first(kinds::FOREIGN) {
        return Ok(why(Cause::Delivered, Some(h)));
    }
    if let Some(h) = first(kinds::LANDING) {
        return Ok(why(Cause::Landed, Some(h)));
    }
    for (_, h) in frames.iter().filter(|(k, _)| *k == kinds::VIEW_OP) {
        if let ViewOpKind::Commit { change } = reader.view_op(h)?.op {
            return Ok(why(Cause::Committed, Some(change)));
        }
    }
    if let Some(h) = first(kinds::REVIEW) {
        return Ok(why(Cause::Reviewed, Some(h)));
    }
    if let Some(h) = first(kinds::ALT_SET) {
        return Ok(why(Cause::AltSet, Some(h)));
    }
    if let Some(h) = first(kinds::VIEW_OP) {
        return Ok(why(Cause::ViewChanged, Some(h)));
    }
    Ok(why(Cause::Written, None))
}

/// The `at_ms` of the last event the batch's other frames give, else the clock.
fn at_ms(reader: &StoreReader, next: &ReadState, frames: &[(u8, Hash)]) -> i64 {
    events::events_for_batch(reader, next.seq(), frames)
        .ok()
        .and_then(|e| e.last().map(|e| e.at_ms))
        .unwrap_or_else(crate::now_ms)
}

#[cfg(test)]
mod tests {
    use super::can_move;
    use rdy_model::Hash;
    use rdy_store::kinds::{self, RefUpdate};
    use rdy_store::segment::Location;
    use rdy_store::{Store, answer_ref, snooze_ref};

    fn ref_update(s: &mut Store, name: &str) -> Hash {
        let at = Location {
            segment: 0,
            offset: 0,
        };
        let r = RefUpdate {
            name: name.into(),
            value: vec![1],
            at,
        };
        s.put(kinds::REF_UPDATE, &r).unwrap()
    }

    /// O15: an `ANSWER` frame and the `answer/` and `pending/` ref updates move nothing; a batch
    /// with another frame still moves by that frame.
    #[test]
    fn di1_an_answer_alone_moves_no_tension() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::create(&d.path().join("s")).unwrap();
        let answer = s.write(vec![(kinds::ANSWER, vec![0])]).unwrap()[0];
        let a = ref_update(&mut s, &answer_ref("P-AAAAA@1"));
        let p = ref_update(&mut s, &snooze_ref("human:nick", "P-AAAAA@1"));
        let view = ref_update(&mut s, "view/work");
        let reader = s.reader();
        let alone = [
            (kinds::ANSWER, answer),
            (kinds::REF_UPDATE, a),
            (kinds::REF_UPDATE, p),
        ];
        assert!(!can_move(&reader, &alone));
        assert!(!can_move(&reader, &alone[..1]));
        let mut with_view = alone.to_vec();
        with_view.push((kinds::REF_UPDATE, view));
        assert!(can_move(&reader, &with_view), "a view ref still moves");
        let mut with_review = alone.to_vec();
        with_review.push((kinds::REVIEW, Hash::of(b"r")));
        assert!(can_move(&reader, &with_review), "a review still moves");
    }

    /// D-4JMPH: a PLAN frame and its `plan/` ref move nothing; a view ref beside them still
    /// moves.
    #[test]
    fn cp8_a_plan_alone_moves_no_tension() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::create(&d.path().join("s")).unwrap();
        let plan = rdy_model::plan::Plan {
            stable: None,
            prev: None,
            view: "work".into(),
            proposal: None,
            answers: vec![],
            heads: vec![],
            provenance: rdy_model::Provenance {
                actor: "agent:a".into(),
                run: None,
                role: rdy_model::Role::Writer,
                at_ms: 1,
            },
            seal: None,
            read_identity: None,
        };
        s.put_plan(&plan).unwrap();
        let alone = s.last_batch().to_vec();
        let view = ref_update(&mut s, "view/work");
        let reader = s.reader();
        let kinds_of: Vec<u8> = alone.iter().map(|(k, _)| *k).collect();
        // the store's first encoding-1 PLAN also records the plan_delta feature, in its batch
        assert_eq!(
            kinds_of,
            [kinds::PLAN, kinds::REF_UPDATE, kinds::REF_UPDATE]
        );
        assert!(!can_move(&reader, &alone));
        let mut with_view = alone.to_vec();
        with_view.push((kinds::REF_UPDATE, view));
        assert!(can_move(&reader, &with_view), "a view ref still moves");
    }
}
