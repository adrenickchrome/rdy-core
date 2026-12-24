//! Structural checks of the typed objects (fsck2, fsck3): view chains and heads, the view-op
//! index, canon's landings against the change -> landing index, the relay and evidence rules of
//! a landing, recorded conflicts, undo chains, the dependency DAG and closed included sets, and
//! the version chains of intents and alternative sets and the links that name them (cfmt1), and
//! the dismissal refs and the reviews they name (rvw1), and the mention review refs and the
//! reviews they name (cc1), and the values of the inbox refs (ib1), and the fold of the
//! TRANSITION records against the open-move tables (ib14), and the ANSWER records and the
//! `answer/` and `pending/` refs (di1), and the SIGNATURE records against the signature table
//! (sig4), and the PLAN records, the `plan/` refs and the plan tables (`crate::plan`).
use crate::StoreReader;
use crate::coord::{ALT_REF, INTENT_REF, key_hash};
use crate::error::StoreError;
use crate::hub_canon::{REPLACED_REF, Replaced, ReplacedKind};
use crate::kinds;
use crate::redaction::StoredFrame;
use crate::review::{DISMISS_REF, MENTION_REF, PAIR_REF, SEMANTIC_REF, mention_key};
use crate::segment::Location;
use crate::transition::TransitionsV1;
use crate::view::{ViewHead, ViewOpKind, resolve};
use rdy_model::foreign::ForeignEvent;
use rdy_model::review::{ReviewSubjectV1, ReviewV1};
use rdy_model::semantic::SemanticTensionV1;
use rdy_model::{
    AltChoice, AltSet, AltStatus, ApprovalEvidence, Assurance, Block, BlockId, Change,
    EvidenceKind, Hash, Intent, LandingRecord, Op, RepoId, Review, ReviewSubject, Verdict,
    pair_key_sides,
};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// What `Store::check_objects` counted in a store that checked clean.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreCheck {
    pub views: usize,
    /// The ops of every view's chain, walked in full.
    pub view_ops: usize,
    /// The sum of `changes` over canon's landings.
    pub landed_changes: usize,
    /// Canon's landings that carry a relay.
    pub relayed: usize,
    /// The conflicts recorded by the `Rebase` ops of every view's chain.
    pub conflicts_recorded: usize,
    /// The `intent/` refs, each with its version chain checked.
    pub intents: usize,
    /// The `alt/` refs, each with its version chain checked.
    pub alt_sets: usize,
    /// The `dismiss/`, `mention/` and `pair/` refs, each naming a review of its own subject.
    pub reviews: usize,
    /// The `semantic/` refs, each with its version chain checked.
    pub tensions: usize,
    /// The `inbox/` refs, each holding a subscription that keeps the inbox rules.
    pub inboxes: usize,
    /// The TRANSITION records, folded in log order into the open tensions and suspects.
    pub transitions: usize,
    /// The ANSWER records, each keeping the answer rules; the `answer/` and `pending/` refs each
    /// name an answer of their own item and family (`crate::answer`).
    pub answers: usize,
    /// The FOREIGN entries, each keeping the foreign log rules (`StoreReader::check_foreign`).
    /// A holder holds none.
    pub foreign: usize,
}

/// What `check_view` found out about one view.
struct ViewCheck {
    ops: usize,
    conflicts: usize,
    included: Arc<Vec<Hash>>,
}

/// The stable ids of the coordination objects, which the links of changes must name.
struct CoordKeys {
    intents: BTreeSet<Hash>,
    alt_sets: BTreeSet<Hash>,
}

impl CoordKeys {
    /// Whether `h` names an intent: one this store's `intent/` refs name, or a held intent
    /// version that starts a chain. A pull or a URL clone takes a change's object edges as
    /// fetched records, the intent's first version among them, and moves no `intent/` ref
    /// (D-KE83X, D-D5J18; a hub's refs are closed, D-DZDB7). There the held object is the intent.
    fn intent(&self, s: &StoreReader, h: &Hash) -> Result<bool, StoreError> {
        if self.intents.contains(h) {
            return Ok(true);
        }
        held_first::<Intent>(s, kinds::INTENT, h, |i| (i.stable, i.prev))
    }

    /// [`CoordKeys::intent`] for an alternative set and the `alt/` refs.
    fn alt_set(&self, s: &StoreReader, h: &Hash) -> Result<bool, StoreError> {
        if self.alt_sets.contains(h) {
            return Ok(true);
        }
        held_first::<AltSet>(s, kinds::ALT_SET, h, |a| (a.stable, a.prev))
    }
}

/// Whether the store holds an object of `kind` at `h` that starts its chain (no stable id and
/// no prev): the stable id of an intent or an alternative set that no ref of this store names.
fn held_first<T: DeserializeOwned + 'static>(
    s: &StoreReader,
    kind: u8,
    h: &Hash,
    chain: impl Fn(&T) -> (Option<Hash>, Option<Hash>),
) -> Result<bool, StoreError> {
    if !s.has_kind(kind, h)? {
        return Ok(false);
    }
    let v: T = s.get_typed(kind, h)?;
    Ok(chain(&v) == (None, None))
}

fn bad(m: String) -> StoreError {
    StoreError::Decode(m)
}

fn variant(k: &ViewOpKind) -> &'static str {
    match k {
        ViewOpKind::Create { .. } => "Create",
        ViewOpKind::Fork { .. } => "Fork",
        ViewOpKind::Commit { .. } => "Commit",
        ViewOpKind::Include { .. } => "Include",
        ViewOpKind::Exclude { .. } => "Exclude",
        ViewOpKind::Rebase { .. } => "Rebase",
        ViewOpKind::Undo { .. } => "Undo",
        ViewOpKind::Close { .. } => "Close",
        ViewOpKind::Own { .. } => "Own",
    }
}

impl StoreReader {
    /// Checks the view chains, their heads and index entries, canon's landings (relay and evidence
    /// rules included), recorded conflicts, undo chains, the dependency DAG, the closure of every
    /// view's included set, the version chains of intents and alternative sets, the links that
    /// name them, the dismissal, mention review and verdict refs, the semantic tension chains, the
    /// inbox refs, the open-proposal table, the answers and the meta refs; the first failure found
    /// is a `StoreError::Decode`.
    pub fn check_objects(&self) -> Result<StoreCheck, StoreError> {
        let mut views = 0;
        let mut view_ops = 0;
        let mut conflicts_recorded = 0;
        let mut sets: Vec<(String, ViewHead, Arc<Vec<Hash>>)> = vec![];
        // the fetched view histories, read once and only when a view needs them
        let mut fetched: Option<BTreeMap<String, BTreeSet<Hash>>> = None;
        for (key, bytes) in self.refs_with_prefix("view/")? {
            let name = &key["view/".len()..];
            let head: ViewHead = postcard::from_bytes(&bytes)
                .map_err(|_| bad(format!("view {name:?}: its ref is not a view head")))?;
            let c = self.check_view(name, &head, &mut fetched)?;
            view_ops += c.ops;
            conflicts_recorded += c.conflicts;
            sets.push((name.to_string(), head, c.included));
            views += 1;
        }
        // the open-proposal table holds exactly the `open/` refs that name a proposal (R5), both
        // read at one point so a live writer's propose or landing is not a false failure (rdr1)
        if !self.index().open_proposals_match_refs()? {
            return Err(bad(
                "the open proposal table differs from the open refs; run rdy reindex".to_string(),
            ));
        }
        let landings = self.landings()?;
        // an incomplete history's frontier: its edges behind the frontier may be absent (the
        // canon state link table, D-4PV25); every held record is still checked
        let frontier = self.history_frontier()?;
        let mut landed_changes = 0;
        let mut relayed = 0;
        for (l, rec) in &landings {
            if frontier == Some(*l) {
                self.check_frontier_landing(l, rec)?;
                landed_changes += rec.changes.len();
                continue;
            }
            self.check_landing_fields(l, rec)?;
            if rec.relayed_by.is_some() {
                relayed += 1;
            }
            for c in &rec.changes {
                if !self.has_kind(kinds::CHANGE, c)? {
                    return Err(bad(format!("landing {l}: change {c} is missing")));
                }
            }
            landed_changes += rec.changes.len();
        }
        // the index's landed rows are derived from canon as far as the incomplete history's
        // frontier until the completion's reindex rebuilds them from the held records: a full
        // check (`full_history_reader`) checks every record and edge past the frontier, and the
        // rows against the chain to the frontier, as they stand
        let index_frontier = match frontier {
            None if self.is_full_history() => self.partial_history()?.map(|h| h.frontier),
            _ => None,
        };
        match index_frontier.and_then(|f| landings.iter().position(|(l, _)| *l == f)) {
            Some(at) => self.check_landed(&landings[..=at])?,
            None => self.check_landed(&landings)?,
        }
        let intents = self
            .check_chains::<Intent>(kinds::INTENT, INTENT_REF, "intent", |i| (i.stable, i.prev))?;
        let alt_sets =
            self.check_chains::<AltSet>(kinds::ALT_SET, ALT_REF, "alternative set", |s| {
                (s.stable, s.prev)
            })?;
        let keys = CoordKeys {
            intents: intents.iter().map(|(k, _)| *k).collect(),
            alt_sets: alt_sets.iter().map(|(k, _)| *k).collect(),
        };
        self.check_alt_sets(&alt_sets, &sets, &landings, &keys)?;
        self.check_dag(&landings, &sets, &keys)?;
        let reviews =
            self.check_dismissals()? + self.check_mention_reviews()? + self.check_verdicts()?;
        let tensions = self.check_semantic()?;
        let inboxes = self.check_inboxes()?;
        let transitions = self.check_transitions()?;
        let answers = self.check_answers()?;
        self.check_plans()?;
        self.check_signatures()?;
        self.check_carried()?;
        self.check_carried_records()?;
        self.check_check_refs()?;
        self.check_meta()?;
        let foreign = self.check_foreign()?;
        Ok(StoreCheck {
            views,
            view_ops,
            landed_changes,
            relayed,
            conflicts_recorded,
            intents: intents.len(),
            alt_sets: alt_sets.len(),
            reviews,
            tensions,
            inboxes,
            transitions,
            answers,
            foreign,
        })
    }

    /// The index's landed rows are the ones canon's records give (D-QCE8M, D-NME32): each
    /// change a landing of canon's chain carries, and each change its `replayed_from` chain
    /// reaches, reads the oldest such landing, and no other change reads landed. `landings` is
    /// canon's chain, newest first. A missing row or another landing is `landing {l}: the index
    /// has {other:?} as the landing of change {c}; run rdy reindex`; a row canon does not give is
    /// `the index has landing {l} as the landing of change {c}, which canon does not carry; run
    /// rdy reindex`. A held or replaced chain is checked by its own chain rules, never here.
    /// Canon's head and the rows are read at one point, so a live writer's landing is no false
    /// failure; the chain is `landings` when that head is its newest, else read from that head.
    fn check_landed(&self, landings: &[(Hash, LandingRecord)]) -> Result<(), StoreError> {
        let (head, rows) = self.index().canon_and_landed()?;
        let read;
        let chain = if head == landings.first().map(|(h, _)| *h) {
            landings
        } else {
            let mut out = vec![];
            let mut cur = head;
            while let Some(h) = cur {
                let rec = self.landing(&h)?;
                cur = rec.prev;
                out.push((h, rec));
            }
            read = out;
            &read[..]
        };
        let rows: HashMap<Hash, Hash> = rows.into_iter().collect();
        let mut want: HashMap<Hash, Hash> = HashMap::new();
        let mut order: Vec<(Hash, Hash)> = Vec::new();
        for (l, rec) in chain.iter().rev() {
            for c in &rec.changes {
                let mut next = Some(*c);
                // a replay chain is no longer than the changes it names; a longer one loops
                let mut seen: HashSet<Hash> = HashSet::new();
                while let Some(x) = next {
                    if !seen.insert(x) {
                        break;
                    }
                    if let std::collections::hash_map::Entry::Vacant(e) = want.entry(x) {
                        e.insert(*l);
                        order.push((x, *l));
                    }
                    next = if self.has_kind(kinds::CHANGE, &x)? {
                        self.change(&x)?.links.replayed_from
                    } else {
                        None
                    };
                }
            }
        }
        // newest landing first, as the chain is read
        for (c, l) in order.iter().rev() {
            match rows.get(c).copied() {
                Some(o) if o == *l => {}
                other => {
                    return Err(bad(format!(
                        "landing {l}: the index has {other:?} as the landing of change {c}; run rdy reindex"
                    )));
                }
            }
        }
        for (c, l) in &rows {
            if !want.contains_key(c) {
                return Err(bad(format!(
                    "the index has landing {l} as the landing of change {c}, which canon does not carry; run rdy reindex"
                )));
            }
        }
        Ok(())
    }

    /// Every record that may hold a carried shape keeps the carried record rules
    /// (`crate::carried_records::validate`): its structure and the bindings of what it names.
    pub(crate) fn check_carried_records(&self) -> Result<(), StoreError> {
        for kind in crate::object_refs::PORTABLE_KINDS {
            if !crate::carried_records::may_carry(kind) {
                continue;
            }
            let mut hashes = vec![];
            self.for_each_object_of(kind, |h| {
                hashes.push(h);
                Ok(())
            })?;
            for h in hashes {
                let (raw, payload) = match self.get_kind_raw(kind, &h) {
                    Ok(f) => f,
                    Err(StoreError::Redacted { .. }) => continue,
                    Err(e) => return Err(e),
                };
                let key = crate::object_refs::ObjectKey { kind, hash: h };
                crate::carried_records::validate(
                    &mut crate::carried_records::StoreObjects(self),
                    key,
                    raw,
                    &payload,
                )?;
            }
        }
        Ok(())
    }

    /// Every `check/<hash>` ref names the CHECK_REQUEST of that hash (`invalid check ref`).
    fn check_check_refs(&self) -> Result<(), StoreError> {
        for (name, value) in self.refs_with_prefix(crate::carried_records::CHECK_REF_PREFIX)? {
            let named = crate::carried_records::check_ref_key(&name);
            let value = crate::index::hash_from(&value, &format!("{name} ref")).ok();
            match (named, value) {
                (Some(k), Some(v)) if k == v && self.has_kind(kinds::CHECK_REQUEST, &v)? => {}
                (_, v) => {
                    return Err(crate::carried_records::refusal(
                        &v.unwrap_or(Hash([0; 32])),
                        kinds::CHECK_REQUEST,
                        crate::carried_records::CHECK_REF,
                    ));
                }
            }
        }
        Ok(())
    }

    /// Every span of every carried record has its row in the span index with the span's own
    /// kind, hash, length and residue, and every `held: false` span's row masks its frame: the
    /// zeros it explains read as removed. Otherwise `carried record {hash}: the index does not
    /// remove the span at {segment}:{offset}; run rdy reindex` (a `held: false` span), or `...
    /// does not hold the span ...` (a `held: true` one).
    pub(crate) fn check_carried(&self) -> Result<(), StoreError> {
        let end = Location {
            segment: u32::MAX,
            offset: u64::MAX,
        };
        self.visit_carried(end, &mut |c| {
            for s in &c.record.spans {
                let loc = Location {
                    segment: s.place.segment,
                    offset: s.place.offset,
                };
                let row = self.index().redaction_span_row_at(&loc)?;
                let fits = row.is_some_and(|r| {
                    let span = r.active.span;
                    (span.kind, span.hash, span.len, span.residue)
                        == (s.kind, s.hash, s.len, s.residue)
                        && (s.held || r.masks())
                });
                if !fits {
                    let what = if s.held { "hold" } else { "remove" };
                    return Err(bad(format!(
                        "carried record {}: the index does not {what} the span at {}:{}; run rdy reindex",
                        c.hash, loc.segment, loc.offset
                    )));
                }
            }
            Ok(())
        })
    }

    /// Every SIGNATURE record decodes within its bounds (`signature {hash} has an invalid
    /// record` otherwise), and the signature table holds exactly its rows. A decodable record's
    /// subject is not checked here: a missing or wrong-kind subject is the engine's
    /// E_SIG_OBJECT_MISMATCH, and its statement text the engine's E_SIG_INVALID.
    pub(crate) fn check_signatures(&self) -> Result<(), StoreError> {
        let matches = self
            .index()
            .signature_rows_match(&mut |h| Ok(self.signature(&h)?.subject))?;
        if !matches {
            return Err(bad(
                "the signature table differs from the signature records; run rdy reindex"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Folds every TRANSITION record, in log order from the origin to the end of what the index
    /// holds, into the open tensions and the open suspects (plan M2e2, D-Z0EMP): each record
    /// decodes, keeps the record rules (`TransitionsV1::invalid`) and moves only what it may (a
    /// tension opens only while it is shut, and so on). The fold must equal the index's
    /// open-tension and open-suspect tables. Returns how many records there are.
    fn check_transitions(&self) -> Result<usize, StoreError> {
        let upto = self.index().indexed_upto()?;
        let origin = Location {
            segment: 0,
            offset: 0,
        };
        let mut tensions: BTreeMap<Hash, Hash> = BTreeMap::new();
        let mut suspects: BTreeMap<Hash, Hash> = BTreeMap::new();
        let mut n = 0;
        self.for_each_record_from(origin, upto, |at, frame, _| {
            // by the logical kind: a record of any encoding (`crate::codec`; a cited target or a
            // delivered move takes encoding 1)
            let is_transition = |raw: u8| crate::codec::logical_kind(raw) == kinds::TRANSITION;
            let (raw, hash, payload) = match frame {
                StoredFrame::Present {
                    kind,
                    hash,
                    payload,
                } if is_transition(kind) => (kind, hash, payload),
                // a transition record is never removable: a dropped one is damage
                StoredFrame::Dropped { kind, .. } if is_transition(kind) => {
                    return Err(StoreError::corrupt_at(at));
                }
                _ => return Ok(()),
            };
            let damage = |what: String| bad(format!("transition record {hash}: {what}"));
            let rec: TransitionsV1 = crate::codec::decode_record(raw, payload)
                .map_err(|_| damage("its value does not decode".into()))?;
            if let Some(what) = rec.invalid() {
                return Err(damage(what));
            }
            for t in &rec.resolved {
                if tensions.remove(&t.tension).is_none() {
                    let id = t.tension;
                    return Err(damage(format!(
                        "tension {id} resolves while it is not open"
                    )));
                }
            }
            for t in &rec.opened {
                if tensions.insert(t.tension, hash).is_some() {
                    let id = t.tension;
                    return Err(damage(format!("tension {id} opens while it is open")));
                }
            }
            for m in &rec.gone {
                let key = m.key();
                if suspects.remove(&key).is_none() {
                    return Err(damage(format!("suspect {key} goes while it is not open")));
                }
            }
            for m in &rec.new {
                let key = m.key();
                if suspects.insert(key, hash).is_some() {
                    return Err(damage(format!("suspect {key} is new while it is open")));
                }
            }
            n += 1;
            Ok(())
        })?;
        let tables = |what: &str| bad(format!("transition tables: {what}"));
        if tensions.into_iter().collect::<Vec<_>>() != self.open_tensions()? {
            return Err(tables("the open tension table differs from the log"));
        }
        if suspects.into_iter().collect::<Vec<_>>() != self.open_suspects()? {
            return Err(tables("the open suspect table differs from the log"));
        }
        Ok(n)
    }

    /// Every `dismiss/` ref is keyed by a tension vkey and names a stored review with verdict
    /// `Dismiss` whose subject's vkey is the ref's key. Returns how many refs there are.
    fn check_dismissals(&self) -> Result<usize, StoreError> {
        let mut n = 0;
        for (key, value) in self.refs_with_prefix(DISMISS_REF)? {
            let vkey: Hash = key
                .strip_prefix(DISMISS_REF)
                .and_then(|k| k.parse().ok())
                .ok_or_else(|| {
                    bad(format!(
                        "ref {key:?} does not name a dismissal by its tension vkey"
                    ))
                })?;
            let h = crate::index::hash_from(&value, &format!("dismissal ref {vkey}"))?;
            let r: Review = match self.get_typed(kinds::REVIEW, &h) {
                Err(StoreError::NotFound(_)) => {
                    return Err(bad(format!("dismissal {vkey}: {h} is not a stored review")));
                }
                r => r?,
            };
            if r.verdict != Verdict::Dismiss {
                return Err(bad(format!(
                    "dismissal {vkey}: review {h} is not a dismissal"
                )));
            }
            if r.vkey() != Some(vkey) {
                return Err(bad(format!(
                    "dismissal {vkey}: review {h} is for another tension"
                )));
            }
            n += 1;
        }
        Ok(n)
    }

    /// Every `mention/` ref is keyed by a block and an entity and names a stored review of that
    /// mention with verdict `Dismiss` or `Restore`. Returns how many refs there are.
    fn check_mention_reviews(&self) -> Result<usize, StoreError> {
        let mut n = 0;
        for (key, value) in self.refs_with_prefix(MENTION_REF)? {
            let (block, entity) = mention_key(&key)?;
            let at = format!("mention {block}/{entity}");
            let h = crate::index::hash_from(&value, &format!("{at} ref"))?;
            let r: Review = match self.get_typed(kinds::REVIEW, &h) {
                Err(StoreError::NotFound(_)) => {
                    return Err(bad(format!("{at}: {h} is not a stored review")));
                }
                r => r?,
            };
            match &r.subject {
                ReviewSubject::Mention {
                    block: b,
                    entity: e,
                } => {
                    if (b, e) != (&block, &entity) {
                        return Err(bad(format!("{at}: review {h} is for another mention")));
                    }
                }
                _ => {
                    return Err(bad(format!("{at}: review {h} is not a mention review")));
                }
            }
            // A new verdict must decide here whether it is a mention's.
            match r.verdict {
                Verdict::Dismiss | Verdict::Restore => {}
                Verdict::Tension
                | Verdict::NoTension
                | Verdict::Pass
                | Verdict::Concern
                | Verdict::Fail => {
                    return Err(bad(format!("{at}: review {h} is not a mention review")));
                }
            }
            n += 1;
        }
        Ok(n)
    }

    /// Every `pair/` ref is keyed by a pair key and names a stored review of that pair (two items
    /// with distinct blocks) with verdict `Tension` or `NoTension`; a `Tension` verdict has its
    /// `semantic/<key>` ref, as `put_verdict` writes them in one batch. Returns how many refs
    /// there are.
    fn check_verdicts(&self) -> Result<usize, StoreError> {
        let mut n = 0;
        for (key, value) in self.refs_with_prefix(PAIR_REF)? {
            let key = key_hash(&key, PAIR_REF, "verdict")?;
            let h = crate::index::hash_from(&value, &format!("verdict ref {key}"))?;
            let r: ReviewV1 = match self.get_typed(kinds::REVIEW, &h) {
                Err(StoreError::NotFound(_)) => {
                    return Err(bad(format!("pair {key}: {h} is not a stored review")));
                }
                r => r?,
            };
            let on_this_pair = matches!(
                &r.subject,
                ReviewSubjectV1::Pair { key: k, items }
                    if *k == key
                        && items.len() == 2
                        && items[0].target() != items[1].target()
                        && pair_key_sides(items) == key
            );
            if !on_this_pair || !matches!(r.verdict, Verdict::Tension | Verdict::NoTension) {
                return Err(bad(format!(
                    "pair {key}: review {h} is not a verdict on this pair"
                )));
            }
            if r.verdict == Verdict::Tension
                && self.get_ref(&format!("{SEMANTIC_REF}{key}"))?.is_none()
            {
                return Err(bad(format!(
                    "pair {key}: tension verdict {h} has no semantic tension record"
                )));
            }
            n += 1;
        }
        Ok(n)
    }

    /// Every `semantic/` ref is keyed by a pair key and names a version chain of that pair: the
    /// first version follows from the `tension` verdict `pair/<key>` names (no prev, not blocking,
    /// no relay), and a second version, if any, is an acceptance of the first (blocking, with its
    /// pair, verdict and advice). A chain has at most two versions. Returns how many refs there are.
    fn check_semantic(&self) -> Result<usize, StoreError> {
        let mut n = 0;
        for (key, value) in self.refs_with_prefix(SEMANTIC_REF)? {
            let key = key_hash(&key, SEMANTIC_REF, "semantic tension")?;
            let latest = crate::index::hash_from(&value, &format!("semantic tension ref {key}"))?;
            let read = |h: &Hash| -> Result<SemanticTensionV1, StoreError> {
                match self.get_typed(kinds::TENSION, h) {
                    Err(StoreError::NotFound(_)) => Err(bad(format!(
                        "semantic tension {key}: version {h} is not a stored semantic tension"
                    ))),
                    r => r,
                }
            };
            let head = read(&latest)?;
            let (first_h, first) = match head.prev {
                None => (latest, head.clone()),
                Some(p) => (p, read(&p)?),
            };
            if head.prev.is_some() {
                let accepts = first.prev.is_none()
                    && head.key == key
                    && head.blocking
                    && head.advice.is_some()
                    && (&head.items, head.review, &head.advice)
                        == (&first.items, first.review, &first.advice);
                if !accepts {
                    return Err(bad(format!(
                        "semantic tension {key}: version {latest} is not an acceptance of the first"
                    )));
                }
            }
            let verdict = match self.get_ref(&format!("{PAIR_REF}{key}"))? {
                Some(v) => Some(crate::index::hash_from(&v, &format!("verdict ref {key}"))?),
                None => None,
            };
            let follows = first.key == key
                && verdict == Some(first.review)
                && !first.blocking
                && first.relay.is_none()
                && first.relayed_by.is_none()
                && match self.get_typed::<ReviewV1>(kinds::REVIEW, &first.review) {
                    Err(StoreError::NotFound(_)) => false,
                    r => {
                        let r = r?;
                        r.verdict == Verdict::Tension
                            && matches!(&r.subject, ReviewSubjectV1::Pair { items, .. } if *items == first.items)
                    }
                };
            if !follows {
                return Err(bad(format!(
                    "semantic tension {key}: version {first_h} does not follow from the pair's \
                     tension verdict"
                )));
            }
            n += 1;
        }
        Ok(n)
    }

    /// Every ref under `prefix` names an object of `kind`, and walking `prev` from it reaches a
    /// first version (no `stable`, no `prev`) whose hash is the ref's key; every version on the way
    /// has `stable == Some(key)`. Returns (stable id, latest version) per ref, in key order.
    fn check_chains<T: DeserializeOwned + 'static>(
        &self,
        kind: u8,
        prefix: &str,
        what: &str,
        chain: impl Fn(&T) -> (Option<Hash>, Option<Hash>),
    ) -> Result<Vec<(Hash, T)>, StoreError> {
        let mut out = vec![];
        for (key, value) in self.refs_with_prefix(prefix)? {
            let stable = key_hash(&key, prefix, what)?;
            let latest = crate::index::hash_from(&value, &format!("{what} ref {stable}"))?;
            let read = |h: &Hash| -> Result<T, StoreError> {
                match self.get_typed(kind, h) {
                    Err(StoreError::NotFound(_)) => Err(bad(format!(
                        "{what} {stable}: version {h} is not a stored {what}"
                    ))),
                    r => r,
                }
            };
            let head = read(&latest)?;
            let mut cur = (latest, chain(&head));
            loop {
                let (h, (s, prev)) = cur;
                match (s, prev) {
                    (None, None) if h == stable => break,
                    (None, None) => {
                        return Err(bad(format!(
                            "{what} {stable}: its chain starts at {h}, not at its stable id"
                        )));
                    }
                    (Some(s), Some(p)) if s == stable => cur = (p, chain(&read(&p)?)),
                    _ => {
                        return Err(bad(format!(
                            "{what} {stable}: version {h} has stable {s:?} and prev {prev:?}"
                        )));
                    }
                }
            }
            out.push((stable, head));
        }
        Ok(out)
    }

    /// The latest version of each set names member views that exist, and a chosen set names a
    /// landing that records the choice; every landing of canon that records a choice names a
    /// set whose latest version is chosen. A landing that chooses from a set no `alt/` ref
    /// names needs only the set's held first version: a pull or a URL clone takes the landing's
    /// object edges and no ref, and the set's later versions and member views stay with the
    /// store that wrote them (D-KE83X, D-D5J18).
    ///
    /// A pull changes no set. So the landing a set names is one of canon, or one that left it:
    /// a canon landing reaches it through `rebased_from` (a replay), or a `replaced/` mark
    /// reaches it. A canon landing that records a choice is the one its set names, or reaches
    /// that one through `rebased_from`.
    fn check_alt_sets(
        &self,
        sets: &[(Hash, AltSet)],
        views: &[(String, ViewHead, Arc<Vec<Hash>>)],
        landings: &[(Hash, LandingRecord)],
        keys: &CoordKeys,
    ) -> Result<(), StoreError> {
        let names: HashSet<&str> = views.iter().map(|(n, _, _)| n.as_str()).collect();
        let canon: HashMap<&Hash, &LandingRecord> = landings.iter().map(|(h, r)| (h, r)).collect();
        // the landings that left canon and a set may still name, read only when one is named
        let mut left: Option<HashSet<Hash>> = None;
        for (key, set) in sets {
            for m in &set.members {
                if !names.contains(m.view.as_str()) {
                    return Err(bad(format!(
                        "alternative set {key}: member view {} does not exist",
                        m.view
                    )));
                }
            }
            if let AltStatus::Chosen { member, landing } = &set.status {
                let want = AltChoice {
                    set: *key,
                    member: member.clone(),
                };
                let read;
                let rec = match canon.get(landing) {
                    Some(rec) => *rec,
                    None => {
                        if left.is_none() {
                            left = Some(self.landings_off_canon(landings)?);
                        }
                        if !left.as_ref().is_some_and(|l| l.contains(landing)) {
                            return Err(bad(format!(
                                "alternative set {key}: chosen by landing {landing}, which is not in canon's chain"
                            )));
                        }
                        read = self.landing(landing)?;
                        &read
                    }
                };
                if rec.chosen.as_ref() != Some(&want) {
                    return Err(bad(format!(
                        "alternative set {key}: landing {landing} does not record choosing {member}"
                    )));
                }
            }
        }
        let latest: HashMap<&Hash, &AltSet> = sets.iter().map(|(k, s)| (k, s)).collect();
        for (l, rec) in landings {
            let Some(c) = &rec.chosen else { continue };
            match latest.get(&c.set).map(|s| &s.status) {
                None if keys.alt_set(self, &c.set)? => {}
                None => {
                    return Err(bad(format!(
                        "landing {l}: chooses from alternative set {}, which does not exist",
                        c.set
                    )));
                }
                Some(AltStatus::Chosen { landing, .. }) if landing == l => {}
                Some(AltStatus::Chosen { member, landing })
                    if *member == c.member
                        && self
                            .landings_reached(rec.rebased_from.clone(), false)?
                            .contains(landing) => {}
                Some(_) => {
                    return Err(bad(format!(
                        "landing {l}: alternative set {} does not record this landing as its choice",
                        c.set
                    )));
                }
            }
        }
        Ok(())
    }

    /// The landings that canon (`landings`) replays, through `rebased_from` to any depth, and
    /// those that a `replaced/` mark reaches through `prev` and `rebased_from`.
    fn landings_off_canon(
        &self,
        landings: &[(Hash, LandingRecord)],
    ) -> Result<HashSet<Hash>, StoreError> {
        let replayed = landings.iter().flat_map(|(_, r)| r.rebased_from.clone());
        let mut out = self.landings_reached(replayed.collect(), false)?;
        let mut marked = vec![];
        for (name, value) in self.refs_with_prefix(REPLACED_REF)? {
            if Replaced::decode(&value).is_ok_and(|m| m.kind == ReplacedKind::Landing) {
                marked.extend(name[REPLACED_REF.len()..].parse::<Hash>().ok());
            }
        }
        out.extend(self.landings_reached(marked, true)?);
        Ok(out)
    }

    /// The held landings among `from` and those they reach through `rebased_from`, and through
    /// `prev` too when `prev` is set.
    fn landings_reached(
        &self,
        mut from: Vec<Hash>,
        prev: bool,
    ) -> Result<HashSet<Hash>, StoreError> {
        let mut seen = HashSet::new();
        while let Some(l) = from.pop() {
            if seen.contains(&l) || !self.has_kind(kinds::LANDING, &l)? {
                continue;
            }
            seen.insert(l);
            let rec = self.landing(&l)?;
            from.extend(rec.prev.filter(|_| prev));
            from.extend(rec.rebased_from);
        }
        Ok(seen)
    }

    /// The relay and evidence rules of one landing, and its references to other objects
    /// ([`landing_field_rules`] over this store). The view of the landed proposal is read only
    /// for a local landing with card evidence ([`landing_reads_proposal_view`]); a proposal the
    /// store does not hold gives none, and its reference is the typed checks' to report.
    ///
    /// Then the reverse of the policy rule (O25): a landing read at encoding 1 or more with
    /// `assurance: policy` names its policy, else `landing <l>: assurance is policy but it names
    /// no policy`. An encoding-0 landing has no `policy` field. A take and a load do not run it.
    pub(crate) fn check_landing_fields(
        &self,
        l: &Hash,
        rec: &LandingRecord,
    ) -> Result<(), StoreError> {
        let view =
            if landing_reads_proposal_view(rec) && self.has_kind(kinds::PROPOSAL, &rec.proposal)? {
                Some(self.proposal(&rec.proposal)?.view)
            } else {
                None
            };
        landing_field_rules(l, rec, view.as_deref(), &mut |kind, h| {
            self.has_kind(kind, h)
        })?;
        if rec.assurance == Assurance::Policy
            && rec.policy.is_none()
            && rec.read_identity.is_none_or(|i| i.version >= 1)
        {
            return Err(bad(format!(
                "landing {l}: assurance is policy but it names no policy"
            )));
        }
        Ok(())
    }

    /// The landing field rules of an incomplete history's frontier landing `l` (`rec`), edge by
    /// edge against the canon state link table (D-4PV25): its value rules and the policy rule
    /// as every landing's; each frontier edge (`prev`, `proposal`, `approved_version`, each
    /// change, `assessment`, each `rebased_from`) may be absent, and when it is held it is held
    /// as its kind. An edge held only as another kind is the record's damage.
    pub(crate) fn check_frontier_landing(
        &self,
        l: &Hash,
        rec: &LandingRecord,
    ) -> Result<(), StoreError> {
        // whether `h`, held or not, may be the edge of kind `kind`: held as that kind, or not
        // held as any kind
        let edge = |kind: u8, h: &Hash| -> Result<bool, StoreError> {
            if self.has_kind(kind, h)? {
                return Ok(true);
            }
            for other in 1..=kinds::SNAPSHOT_DELTA {
                if other != kind && self.has_kind(other, h)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        landing_field_rules(l, rec, None, &mut |kind, h| edge(kind, h))?;
        // its state, never absent, is the canonical encoding of its map (the take's rule)
        if let Ok((raw, payload)) = self.get_kind_raw(kinds::SNAPSHOT, &rec.state)
            && !crate::snapshot::canonical_snapshot(raw, &payload)
        {
            return Err(bad(crate::snapshot::noncanonical_snapshot(&rec.state)));
        }
        if rec.assurance == Assurance::Policy
            && rec.policy.is_none()
            && rec.read_identity.is_none_or(|i| i.version >= 1)
        {
            return Err(bad(format!(
                "landing {l}: assurance is policy but it names no policy"
            )));
        }
        let edges = rec
            .prev
            .iter()
            .map(|h| (kinds::LANDING, h, "prev"))
            .chain(std::iter::once((
                kinds::PROPOSAL,
                &rec.proposal,
                "proposal",
            )))
            .chain(rec.changes.iter().map(|h| (kinds::CHANGE, h, "change")))
            .chain(
                rec.assessment
                    .iter()
                    .map(|h| (kinds::ASSESSMENT, h, "assessment")),
            );
        for (kind, h, what) in edges {
            if !edge(kind, h)? {
                return Err(bad(format!(
                    "landing {l}: its {what} {h} is held as another kind of record"
                )));
            }
        }
        Ok(())
    }

    /// A change that the check follows, or None when it is not stored (its absence is reported
    /// where a change of the checked sets names it).
    pub(crate) fn change_for_dag(
        &self,
        cache: &mut HashMap<Hash, Option<Arc<Change>>>,
        c: &Hash,
    ) -> Result<Option<Arc<Change>>, StoreError> {
        if let Some(v) = cache.get(c) {
            return Ok(v.clone());
        }
        let v = match self.change(c) {
            Ok(ch) => Some(Arc::new(ch)),
            Err(StoreError::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        cache.insert(*c, v.clone());
        Ok(v)
    }

    /// Every dep of every change of every view's set and every landing exists; the deps have no
    /// cycle; each view's included changes have their deps included or landed at or before the
    /// view's base; and each of those changes links only to intents and sets that exist.
    fn check_dag(
        &self,
        landings: &[(Hash, LandingRecord)],
        sets: &[(String, ViewHead, Arc<Vec<Hash>>)],
        keys: &CoordKeys,
    ) -> Result<(), StoreError> {
        let mut cache: HashMap<Hash, Option<Arc<Change>>> = HashMap::new();
        // position in canon's chain, newest = 0, and the landing each landed change is in
        let mut position: HashMap<Hash, usize> = HashMap::new();
        let mut landed_at: HashMap<Hash, usize> = HashMap::new();
        for (i, (l, rec)) in landings.iter().enumerate() {
            position.insert(*l, i);
            for c in &rec.changes {
                landed_at.entry(*c).or_insert(i);
            }
        }
        let mut d: BTreeSet<Hash> = landed_at.keys().copied().collect();
        for (_, _, inc) in sets {
            d.extend(inc.iter().copied());
        }
        for c in &d {
            let Some(ch) = self.change_for_dag(&mut cache, c)? else {
                // the sets' own checks report a missing change; a landed one is checked above
                continue;
            };
            for dep in &ch.deps {
                if !self.has_kind(kinds::CHANGE, dep)? {
                    return Err(bad(format!("change {c}: dep {dep} is missing")));
                }
            }
            if let Some(h) = &ch.links.intent
                && !keys.intent(self, h)?
            {
                return Err(bad(format!("change {c}: intent {h} does not exist")));
            }
            if let Some(a) = &ch.links.alternative
                && !keys.alt_set(self, &a.set)?
            {
                return Err(bad(format!(
                    "change {c}: alternative set {} does not exist",
                    a.set
                )));
            }
        }
        self.check_acyclic(&d, &mut cache)?;
        for (name, head, inc) in sets {
            let base_pos = head.base.and_then(|b| position.get(&b).copied());
            let included: HashSet<&Hash> = inc.iter().collect();
            for c in inc.iter() {
                let Some(ch) = self.change_for_dag(&mut cache, c)? else {
                    continue;
                };
                for dep in &ch.deps {
                    let in_base = match (landed_at.get(dep), base_pos) {
                        (Some(at), Some(base)) => *at >= base,
                        _ => false,
                    };
                    if !included.contains(dep) && !in_base {
                        return Err(bad(format!(
                            "view {name:?}: change {c} depends on {dep}, which is neither included nor in the view's base"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// An iterative depth-first search over the deps of `roots`, following into deps outside them.
    pub(crate) fn check_acyclic(
        &self,
        roots: &BTreeSet<Hash>,
        cache: &mut HashMap<Hash, Option<Arc<Change>>>,
    ) -> Result<(), StoreError> {
        let mut done: HashSet<Hash> = HashSet::new();
        let mut on_path: HashSet<Hash> = HashSet::new();
        for root in roots {
            if done.contains(root) {
                continue;
            }
            // (change, index of the next dep to visit)
            let mut stack: Vec<(Hash, usize)> = vec![(*root, 0)];
            on_path.insert(*root);
            while let Some((c, i)) = stack.last().copied() {
                let deps: Vec<Hash> = match self.change_for_dag(cache, &c)? {
                    Some(ch) => ch.deps.clone(),
                    None => vec![],
                };
                match deps.get(i) {
                    Some(dep) => {
                        stack.last_mut().expect("the stack is not empty").1 += 1;
                        if on_path.contains(dep) {
                            return Err(bad(format!("dependency cycle through {dep}")));
                        }
                        if !done.contains(dep) {
                            on_path.insert(*dep);
                            stack.push((*dep, 0));
                        }
                    }
                    None => {
                        stack.pop();
                        on_path.remove(&c);
                        done.insert(c);
                    }
                }
            }
        }
        Ok(())
    }

    /// Checks one view: its chain, head, index entries, recorded conflicts and undo chains. An
    /// indexed op off the chain is allowed when a writer put it on the chain since the walk, when
    /// it is an op of a fetched view history (`StoreReader::sync_fetched_view_ops`), or when a
    /// `replaced/` mark keeps its old chain readable (`StoreReader::replaced_view_ops`), both
    /// read into `fetched` at the first view that needs them.
    fn check_view(
        &self,
        name: &str,
        head: &ViewHead,
        fetched: &mut Option<BTreeMap<String, BTreeSet<Hash>>>,
    ) -> Result<ViewCheck, StoreError> {
        let mut chain: BTreeSet<Hash> = BTreeSet::new();
        let mut checked: Vec<(Hash, ViewOpKind)> = vec![];
        let mut cur = Some(head.head);
        let mut last: Option<(Hash, ViewOpKind)> = None;
        while let Some(h) = cur {
            let op = match self.view_op(&h) {
                Ok(op) => op,
                Err(StoreError::NotFound(_)) => {
                    return Err(bad(format!("view {name:?}: op {h} is missing")));
                }
                Err(e) => return Err(e),
            };
            if op.view != name {
                return Err(bad(format!(
                    "view {name:?}: op {h} belongs to view {:?}",
                    op.view
                )));
            }
            if !chain.insert(h) {
                return Err(bad(format!("view {name:?}: op {h} is on its chain twice")));
            }
            cur = op.prev;
            if matches!(op.op, ViewOpKind::Rebase { .. } | ViewOpKind::Undo { .. }) {
                checked.push((h, op.op.clone()));
            }
            last = Some((h, op.op));
        }
        if let Some((h, kind)) = last
            && !matches!(kind, ViewOpKind::Create { .. } | ViewOpKind::Fork { .. })
        {
            return Err(bad(format!(
                "view {name:?}: its chain starts with {} {h}, not Create or Fork",
                variant(&kind)
            )));
        }
        let included = self.included_at(name, head)?;
        if included.len() as u64 != head.len {
            return Err(bad(format!(
                "view {name:?}: the head says {} changes, the chain gives {}",
                head.len,
                included.len()
            )));
        }
        if let Some(b) = head.base
            && !self.has_kind(kinds::LANDING, &b)?
        {
            return Err(bad(format!("view {name:?}: base {b} is not a landing")));
        }
        for c in included.iter() {
            if !self.has_kind(kinds::CHANGE, c)? {
                return Err(bad(format!("view {name:?}: change {c} is missing")));
            }
        }
        let indexed: BTreeSet<Hash> = self.view_op_ids(name)?.into_iter().collect();
        // ops a writer put on the chain since the walk, and ops of a fetched view history that
        // no pull applied (D-3RSCW: a fetch moves no view ref)
        let newer = if indexed.is_subset(&chain) {
            BTreeSet::new()
        } else {
            self.ops_after(name, &chain)?
        };
        let off: Vec<&Hash> = indexed
            .difference(&chain)
            .filter(|h| !newer.contains(*h))
            .collect();
        if !off.is_empty() && fetched.is_none() {
            // the old chains that a pull's re-chain or a view take marked replaced (D-4E32E)
            let mut f = self.sync_fetched_view_ops()?;
            for (view, ops) in self.replaced_view_ops()? {
                f.entry(view).or_default().extend(ops);
            }
            *fetched = Some(f);
        }
        let of_view = fetched.as_ref().and_then(|f| f.get(name));
        if let Some(h) = off
            .into_iter()
            .find(|h| !of_view.is_some_and(|f| f.contains(*h)))
        {
            return Err(bad(format!(
                "view {name:?}: op {h} is indexed but not on its chain"
            )));
        }
        if let Some(h) = chain.difference(&indexed).next() {
            return Err(bad(format!(
                "view {name:?}: op {h} is on its chain but not indexed; run rdy reindex"
            )));
        }
        let mut conflicts = 0;
        for (h, kind) in &checked {
            match kind {
                ViewOpKind::Rebase { conflicts: cs, .. } => {
                    for c in cs.iter().flat_map(|c| c.sides.iter()) {
                        if let Some(c) = &c.change
                            && !self.has_kind(kinds::CHANGE, c)?
                        {
                            return Err(bad(format!(
                                "view {name:?}: rebase {h} records a conflict side {c} that is not a change"
                            )));
                        }
                    }
                    conflicts += cs.len();
                }
                ViewOpKind::Undo { .. } => {
                    resolve(self, name, h, 0)?;
                }
                _ => {}
            }
        }
        Ok(ViewCheck {
            ops: chain.len(),
            conflicts,
            included,
        })
    }

    /// The ops a writer has put on view `name`'s chain since `chain` was walked: those reached
    /// from the view's current head before the walk meets `chain`. Called after the index was
    /// read, so every op that read saw is on the current head's chain (an index apply moves the
    /// ref and indexes its ops in one commit); this keeps a check that runs beside a live writer
    /// from reporting an op the writer appended after the head it checked.
    fn ops_after(&self, name: &str, chain: &BTreeSet<Hash>) -> Result<BTreeSet<Hash>, StoreError> {
        let mut newer = BTreeSet::new();
        let mut cur = self.view_head(name)?.map(|h| h.head);
        while let Some(h) = cur {
            if chain.contains(&h) || !newer.insert(h) {
                break;
            }
            cur = match self.view_op(&h) {
                Ok(op) if op.view == name => op.prev,
                // a broken newer op is the next check's to report
                _ => None,
            };
        }
        Ok(newer)
    }
}

/// What a foreign entry is, for the chain checks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Delivery,
    Revoked,
    Removal,
}

/// One FOREIGN entry as the chain checks read it: its place in the log, its source's ref, its
/// repo, its kind and the entry it names as `prev`.
struct EntryMeta {
    at: Location,
    source: String,
    repo: RepoId,
    kind: EntryKind,
    prev: Option<Hash>,
}

/// A delivered version: its repo, block id and BLOCK version.
type HeldKey = (RepoId, BlockId, Hash);

/// A Removal entry: its hash, its repo, its proof's apply and the versions it names.
type RemovalOf = (Hash, RepoId, Hash, Vec<(BlockId, Hash)>);

/// The Removal entries that are erasure authorities (D-CN4QJ): those whose proof's apply the
/// store holds, each with what its proof, checked again, approves. A Removal whose apply is not
/// stored authorizes nothing.
struct Authorities {
    /// The `(repo, id, version)` triples a Removal names and its verified proof approves.
    erased: BTreeSet<HeldKey>,
    /// The keys of the verified proofs' records: they stay outside canon, and the local edge
    /// rules do not read them.
    proof_keys: BTreeSet<crate::object_refs::ObjectKey>,
}

impl Authorities {
    /// Whether a Removal authorizes the erasure of version `version` of `id` in `repo`.
    fn removal_authorizes(&self, repo: &RepoId, id: &BlockId, version: &Hash) -> bool {
        self.erased.contains(&(*repo, id.clone(), *version))
    }
}

impl StoreReader {
    /// The foreign log rules (D-FK58A), when the store has `foreign_copy`; returns how many
    /// FOREIGN entries there are. The first failure is `StoreError::Decode`:
    /// - an entry's repo is not the store's own;
    /// - each `prev` names an earlier Delivery of the same source and repo, no two entries name
    ///   the same `prev`, a Revoked entry ends its source, and each source's ref names its newest
    ///   entry (and only a source's ref is under `foreign/`);
    /// - each Delivery's `selection` is the digest of the selection its source's chain rebuilds,
    ///   and its delta fits that selection;
    /// - each delivered version names a stored BLOCK of its id and encoding. One that reads as
    ///   removed is corruption unless it is also local content, an authorized Removal names it
    ///   (one whose proof's apply is stored, whose proof checks again over the store's records
    ///   and approves that version of that id), or the applied request that removed it is this
    ///   project's own request with a cited version target of that version (D-CN4QJ); a stored
    ///   proof that fails is corruption;
    /// - no record of a kind outside [`crate::object_refs::MAY_NAME_FOREIGN`] names a FOREIGN
    ///   entry or a BLOCK version that only a foreign entry holds (a verified proof's records
    ///   are the cited project's, and are not read);
    /// - each foreign pin of a local block names the content (never the version hash) of a
    ///   version that a delivery of its repo holds;
    /// - each version a Removal names is one a delivery of its repo holds.
    pub(crate) fn check_foreign(&self) -> Result<usize, StoreError> {
        if !self
            .store_features()?
            .has(crate::format::FEATURE_FOREIGN_COPY)
        {
            return Ok(0);
        }
        let own = self.repo_id()?;
        let mut hashes = vec![];
        self.for_each_object_of(kinds::FOREIGN, |h| {
            hashes.push(h);
            Ok(())
        })?;
        let mut metas: BTreeMap<Hash, EntryMeta> = BTreeMap::new();
        // each delivered version, with the content and encoding the delivery states
        let mut held: BTreeMap<HeldKey, (Hash, u16)> = BTreeMap::new();
        let mut removals: Vec<RemovalOf> = vec![];
        for h in &hashes {
            let at = self
                .index()
                .typed(kinds::FOREIGN, h)?
                .ok_or_else(|| bad(format!("foreign entry {h} has no place in the log")))?;
            let e = self.foreign_entry(h)?;
            if own == Some(e.repo) {
                return Err(bad(format!(
                    "foreign entry {h}: its repo {} is this store's own repo",
                    e.repo
                )));
            }
            let (kind, prev) = match &e.event {
                ForeignEvent::Delivery {
                    prev,
                    added,
                    changed,
                    ..
                } => {
                    for v in added.iter().chain(changed) {
                        held.entry((e.repo, v.id.clone(), v.version))
                            .or_insert((v.content, v.encoding));
                    }
                    (EntryKind::Delivery, *prev)
                }
                ForeignEvent::Revoked { prev } => (EntryKind::Revoked, Some(*prev)),
                ForeignEvent::Removal { proof, versions } => {
                    removals.push((*h, e.repo, *proof, versions.clone()));
                    (EntryKind::Removal, None)
                }
            };
            metas.insert(
                *h,
                EntryMeta {
                    at,
                    source: crate::foreign::source_ref(&e.source),
                    repo: e.repo,
                    kind,
                    prev,
                },
            );
        }
        self.check_foreign_chains(&metas)?;
        let authorities = self.foreign_authorities(&removals)?;
        let local = self.local_versions(!held.is_empty())?;
        self.check_held_versions(&held, &local, &authorities)?;
        let foreign_only: BTreeSet<Hash> = held
            .keys()
            .map(|(_, _, v)| *v)
            .filter(|v| !local.contains(v))
            .collect();
        self.check_foreign_edges(&foreign_only, &authorities.proof_keys)?;
        self.check_foreign_pins(&held, &foreign_only)?;
        for (h, repo, _, versions) in &removals {
            for (id, v) in versions {
                if !held.contains_key(&(*repo, id.clone(), *v)) {
                    return Err(bad(format!(
                        "foreign removal {h}: version {v} of {id} is not a version a delivery of repo {repo} holds"
                    )));
                }
            }
        }
        Ok(hashes.len())
    }

    /// The chain rules of every source, and its selection digests (see [`Self::check_foreign`]).
    fn check_foreign_chains(&self, metas: &BTreeMap<Hash, EntryMeta>) -> Result<(), StoreError> {
        // each source's first entry and each entry's successor
        let mut first: BTreeMap<&str, Hash> = BTreeMap::new();
        let mut next: BTreeMap<Hash, Hash> = BTreeMap::new();
        let mut count: BTreeMap<&str, usize> = BTreeMap::new();
        for (h, m) in metas {
            if m.kind == EntryKind::Removal {
                continue;
            }
            *count.entry(&m.source).or_default() += 1;
            let Some(p) = m.prev else {
                if let Some(other) = first.insert(&m.source, *h) {
                    return Err(bad(format!(
                        "source {}: entries {other} and {h} both start it",
                        m.source
                    )));
                }
                continue;
            };
            let earlier = metas.get(&p).filter(|pm| {
                pm.kind != EntryKind::Removal
                    && pm.source == m.source
                    && pm.repo == m.repo
                    && pm.at < m.at
            });
            match earlier {
                None => {
                    return Err(bad(format!(
                        "foreign entry {h}: prev {p} is not an earlier entry of source {}",
                        m.source
                    )));
                }
                Some(pm) if pm.kind == EntryKind::Revoked => {
                    return Err(bad(format!(
                        "foreign entry {h}: prev {p} is the revocation that ends source {}",
                        m.source
                    )));
                }
                Some(_) => {}
            }
            if let Some(other) = next.insert(p, *h) {
                return Err(bad(format!(
                    "source {}: entries {other} and {h} both follow {p}",
                    m.source
                )));
            }
        }
        let mut refs: BTreeMap<String, Hash> = BTreeMap::new();
        for (name, value) in self.refs_with_prefix(crate::foreign::FOREIGN_REF_PREFIX)? {
            let h = crate::index::hash_from(&value, &format!("{name} ref"))?;
            refs.insert(name, h);
        }
        for name in refs.keys() {
            if !first.contains_key(name.as_str()) {
                return Err(bad(format!("ref {name} names no source with entries")));
            }
        }
        for (name, start) in &first {
            // the chain, first to newest: each entry has at most one successor
            let mut sel: BTreeMap<BlockId, Hash> = BTreeMap::new();
            let mut cur = *start;
            let mut walked = 0;
            loop {
                walked += 1;
                if walked > crate::foreign::MAX_CHAIN {
                    return Err(bad(format!(
                        "source {name} has more than {} entries",
                        crate::foreign::MAX_CHAIN
                    )));
                }
                if let ForeignEvent::Delivery {
                    added,
                    changed,
                    removed,
                    shells,
                    selection,
                    ..
                } = self.foreign_entry(&cur)?.event
                {
                    crate::foreign::fold_delta(&mut sel, &added, &changed, &removed)
                        .map_err(|e| bad(format!("foreign entry {cur}: {e}")))?;
                    if sel.len() > crate::foreign::MAX_LIST {
                        return Err(bad(format!(
                            "foreign entry {cur}: a selection holds at most {} blocks",
                            crate::foreign::MAX_LIST
                        )));
                    }
                    let rebuilt = rdy_model::foreign::delivery_selection(sel.iter(), &shells)
                        .map_err(|why| {
                            bad(format!("foreign entry {cur}: no selection digest: {why}"))
                        })?;
                    if rebuilt != selection {
                        return Err(bad(format!(
                            "foreign entry {cur}: selection {selection} is not the digest {rebuilt} its source's entries rebuild"
                        )));
                    }
                }
                match next.get(&cur) {
                    Some(n) => cur = *n,
                    None => break,
                }
            }
            if walked != count[*name] {
                return Err(bad(format!(
                    "source {name}: {} of its entries are not on its chain",
                    count[*name] - walked
                )));
            }
            match refs.get(*name) {
                Some(r) if *r == cur => {}
                Some(r) => {
                    return Err(bad(format!(
                        "source {name}: its ref names {r}, not its newest entry {cur}"
                    )));
                }
                None => {
                    return Err(bad(format!(
                        "source {name}: no ref names its newest entry {cur}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// The erasure authorities among `removals` (see [`Authorities`]): each Removal whose apply
    /// is stored has its proof checked again over the store's records; one that fails is
    /// `foreign removal <hash>: its proof does not verify: <reason>`.
    fn foreign_authorities(&self, removals: &[RemovalOf]) -> Result<Authorities, StoreError> {
        let mut out = Authorities {
            erased: BTreeSet::new(),
            proof_keys: BTreeSet::new(),
        };
        let mut checked: BTreeMap<Hash, BTreeSet<(BlockId, Hash)>> = BTreeMap::new();
        for (h, repo, apply, versions) in removals {
            if !self.has_kind(kinds::REDACTION_APPLY, apply)? {
                continue;
            }
            if !checked.contains_key(apply) {
                let proof = crate::foreign_removal::stored_proof(self, *apply).map_err(|e| {
                    bad(format!(
                        "foreign removal {h}: its proof does not verify: {e}"
                    ))
                })?;
                out.proof_keys.extend(proof.keys);
                checked.insert(*apply, proof.approved);
            }
            for (id, v) in versions {
                if checked[apply].contains(&(id.clone(), *v)) {
                    out.erased.insert((*repo, id.clone(), *v));
                }
            }
        }
        Ok(out)
    }

    /// The held landings of this project, off canon included: every held LANDING except the
    /// records of verified foreign-removal proofs, which stay outside canon and outside the
    /// project's own rules (see [`Authorities`]). The foreign log rules check those proofs.
    pub fn project_landings(&self) -> Result<Vec<(Hash, LandingRecord)>, StoreError> {
        let proof_keys = self.foreign_proof_keys()?;
        let mut held = vec![];
        self.for_each_object_of(kinds::LANDING, |h| {
            held.push(h);
            Ok(())
        })?;
        let mut out = Vec::with_capacity(held.len());
        for h in held {
            let key = crate::object_refs::ObjectKey {
                kind: kinds::LANDING,
                hash: h,
            };
            if !proof_keys.contains(&key) {
                out.push((h, self.landing(&h)?));
            }
        }
        Ok(out)
    }

    /// The LANDING records of verified foreign-removal proofs: the held landings that
    /// [`Self::project_landings`] leaves out. They carry no snapshot delta by design, so a
    /// reader of the project's landing maps skips them; empty without `foreign_copy`.
    pub fn foreign_proof_landings(&self) -> Result<BTreeSet<Hash>, StoreError> {
        Ok(self
            .foreign_proof_keys()?
            .into_iter()
            .filter(|k| k.kind == kinds::LANDING)
            .map(|k| k.hash)
            .collect())
    }

    /// The keys of the verified foreign-removal proofs' records (as
    /// [`Self::foreign_authorities`] finds them); empty without `foreign_copy`.
    fn foreign_proof_keys(&self) -> Result<BTreeSet<crate::object_refs::ObjectKey>, StoreError> {
        if !self
            .store_features()?
            .has(crate::format::FEATURE_FOREIGN_COPY)
        {
            return Ok(BTreeSet::new());
        }
        let mut hashes = vec![];
        self.for_each_object_of(kinds::FOREIGN, |h| {
            hashes.push(h);
            Ok(())
        })?;
        let mut removals: Vec<RemovalOf> = vec![];
        for h in hashes {
            let e = self.foreign_entry(&h)?;
            if let ForeignEvent::Removal { proof, versions } = e.event {
                removals.push((h, e.repo, proof, versions));
            }
        }
        Ok(self.foreign_authorities(&removals)?.proof_keys)
    }

    /// The BLOCK versions that local changes create or update to. Empty when `needed` is false.
    fn local_versions(&self, needed: bool) -> Result<BTreeSet<Hash>, StoreError> {
        let mut out = BTreeSet::new();
        if !needed {
            return Ok(out);
        }
        let mut changes = vec![];
        self.for_each_object_of(kinds::CHANGE, |h| {
            changes.push(h);
            Ok(())
        })?;
        for c in changes {
            for op in self.change(&c)?.ops {
                match op {
                    Op::Create { block } | Op::Update { block, .. } => {
                        out.insert(block.version_hash());
                    }
                    Op::Delete { .. } => {}
                }
            }
        }
        Ok(out)
    }

    /// Each delivered version names a stored BLOCK of its id and encoding; a removed one is
    /// local content or an authorized Removal names it.
    fn check_held_versions(
        &self,
        held: &BTreeMap<HeldKey, (Hash, u16)>,
        local: &BTreeSet<Hash>,
        authorities: &Authorities,
    ) -> Result<(), StoreError> {
        for ((repo, id, v), (_, encoding)) in held {
            let what = || format!("foreign version {v} of {repo}/{id}");
            match self.get_kind_raw(kinds::BLOCK, v) {
                Ok((raw, payload)) => {
                    let found = crate::codec::split(raw, &payload)
                        .map_err(|e| bad(format!("{}: {e}", what())))?
                        .version;
                    if found != *encoding {
                        return Err(bad(format!(
                            "{}: its BLOCK has encoding {found}, not {encoding}",
                            what()
                        )));
                    }
                    let b: Block = crate::codec::decode_record(raw, &payload)?;
                    if b.id != *id {
                        return Err(bad(format!("{}: its BLOCK is a block of {}", what(), b.id)));
                    }
                }
                Err(StoreError::Redacted { .. }) => {
                    if !local.contains(v)
                        && !authorities.removal_authorizes(repo, id, v)
                        && !self.cited_request_removed(repo, id, v)?
                    {
                        return Err(bad(format!(
                            "{}: its BLOCK reads as removed, and no authorized Removal names it",
                            what()
                        )));
                    }
                }
                Err(StoreError::NotFound(_)) => {
                    return Err(bad(format!("{}: no BLOCK is stored", what())));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Whether the applied request that removed BLOCK version `version` is a citing project's
    /// own request (D-CN4QJ) whose cited version target names that version of `id` in `repo`.
    fn cited_request_removed(
        &self,
        repo: &RepoId,
        id: &BlockId,
        version: &Hash,
    ) -> Result<bool, StoreError> {
        // a mask whose request is not stored names no request of this project
        let Some(request) = self.redaction_of(kinds::BLOCK, version)? else {
            return Ok(false);
        };
        if !self.has_kind(kinds::REDACTION, &request)? {
            return Ok(false);
        }
        let target = rdy_model::redaction::RedactTarget::ForeignVersion {
            repo: *repo,
            id: id.clone(),
            version: *version,
        };
        Ok(self.redaction_request(&request)?.targets.contains(&target))
    }

    /// No record of a kind outside [`crate::object_refs::MAY_NAME_FOREIGN`] names a FOREIGN
    /// entry or a version in `foreign_only`. A removed record has no edge to read, and a
    /// verified foreign removal's proof record (`proof_keys`) is the cited project's, outside
    /// canon.
    fn check_foreign_edges(
        &self,
        foreign_only: &BTreeSet<Hash>,
        proof_keys: &BTreeSet<crate::object_refs::ObjectKey>,
    ) -> Result<(), StoreError> {
        let names_foreign = |kind: Option<u8>, h: &Hash| -> Result<Option<String>, StoreError> {
            let entry = match kind {
                Some(kinds::FOREIGN) => true,
                None => self.has_kind(kinds::FOREIGN, h)?,
                Some(_) => false,
            };
            if entry {
                return Ok(Some(format!("foreign entry {h}")));
            }
            if matches!(kind, None | Some(kinds::BLOCK)) && foreign_only.contains(h) {
                return Ok(Some(format!(
                    "version {h}, which only a foreign entry holds"
                )));
            }
            Ok(None)
        };
        let features = crate::snapshot::held_features(self)?;
        for &kind in crate::object_refs::portable_kinds() {
            if crate::object_refs::may_name_foreign(kind) || kind == kinds::BLOB_CHUNK {
                continue;
            }
            let mut hashes = vec![];
            self.for_each_object_of(kind, |h| {
                hashes.push(h);
                Ok(())
            })?;
            for h in hashes {
                let key = crate::object_refs::ObjectKey { kind, hash: h };
                if proof_keys.contains(&key) {
                    continue;
                }
                let (raw, payload) = match self.get_kind_raw(kind, &h) {
                    Ok(f) => f,
                    Err(StoreError::Redacted { .. }) => continue,
                    Err(e) => return Err(e),
                };
                let refs = crate::object_refs::refs_of(&features, raw, &payload)
                    .map_err(|e| bad(format!("object {key}: {e}")))?;
                for r in refs {
                    if let Some(what) = names_foreign(r.kind, &r.hash)? {
                        return Err(bad(format!("object {key} names {what}")));
                    }
                }
            }
        }
        Ok(())
    }

    /// Each foreign pin of a block that is not foreign-only names the content of a version that
    /// a delivery of its repo holds: the pin's content is compared with the delivered content
    /// hashes, never with a BLOCK version hash.
    fn check_foreign_pins(
        &self,
        held: &BTreeMap<HeldKey, (Hash, u16)>,
        foreign_only: &BTreeSet<Hash>,
    ) -> Result<(), StoreError> {
        let contents: BTreeSet<(RepoId, &BlockId, Hash)> = held
            .iter()
            .map(|((repo, id, _), (content, _))| (*repo, id, *content))
            .collect();
        let mut blocks = vec![];
        self.for_each_object_of(kinds::BLOCK, |h| {
            if !foreign_only.contains(&h) {
                blocks.push(h);
            }
            Ok(())
        })?;
        for v in blocks {
            let (raw, payload) = match self.get_kind_raw(kinds::BLOCK, &v) {
                Ok(f) => f,
                Err(StoreError::Redacted { .. }) => continue,
                Err(e) => return Err(e),
            };
            let encoding = crate::codec::split(raw, &payload)
                .map_err(|e| bad(format!("block {v}: {e}")))?
                .version;
            if encoding != rdy_model::encoding::BLOCK_FOREIGN_ENCODING {
                continue;
            }
            let b: Block = crate::codec::decode_record(raw, &payload)?;
            for (target, pin) in &b.foreign.pins {
                if !contents.contains(&(target.repo, &target.id, pin.content)) {
                    return Err(bad(format!(
                        "block {v}: its pin of {target} names content {}, which no delivered version holds",
                        pin.content
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The prefix of the internal view of a re-affirmation card's isolated landing (D-CQMA4): the
/// view is `reaffirm-` and the first 12 hex digits of the card's hash ([`reaffirm_view`]).
pub const REAFFIRM_VIEW_PREFIX: &str = "reaffirm-";

/// The label of a re-affirmation card's option that lands its members (`o1`).
pub const REAFFIRM_HOLD_LABEL: &str = "They still hold";

/// The internal view of the isolated landing of the re-affirmation card whose hash is `card`.
pub fn reaffirm_view(card: &Hash) -> String {
    format!("{REAFFIRM_VIEW_PREFIX}{}", card.short())
}

/// Whether the field rules of landing `rec` read the view of its landed proposal: a local
/// landing with card evidence. No rule reads that view since local card evidence stopped
/// depending on it (D-6M0AF); the readers still pass it to [`landing_field_rules`].
pub fn landing_reads_proposal_view(rec: &LandingRecord) -> bool {
    rec.assurance == Assurance::Local
        && rec
            .evidence
            .as_ref()
            .is_some_and(|e| e.kind == EvidenceKind::Card)
}

/// The one field rule of local card evidence (D-CQMA4, D-6M0AF), which the landing writer's
/// evidence check and [`landing_field_rules`] share: a landing with no relay may record card
/// evidence exactly when it names a card hash, whatever the landed proposal's view and the chosen
/// label (a re-affirmation card's isolated landing, and an approval in the local approver UI).
/// Local card evidence with no card hash, and all local text evidence, keeps its refusal.
pub fn local_card_evidence_allowed(e: &ApprovalEvidence) -> bool {
    e.kind == EvidenceKind::Card && e.card_hash.is_some()
}

/// The relay and evidence rules of landing `l` (record `rec`), and its references to other
/// objects: each `rebased_from` names a landing and `approved_version` a proposal, as
/// `has_kind(kind, hash)` reads the objects. `_proposal_view` is the view of the landed proposal
/// (`rec.proposal`) when the caller read it; no rule reads it now: local card evidence passes
/// through [`local_card_evidence_allowed`] alone. The one list of landing rules: the project's
/// fsck, the holder's fsck and a holder's take (over the upload and the holder) apply it.
/// `StoreError::Decode` names the broken rule.
pub fn landing_field_rules<E: From<StoreError>>(
    l: &Hash,
    rec: &LandingRecord,
    _proposal_view: Option<&str>,
    has_kind: &mut dyn FnMut(u8, &Hash) -> Result<bool, E>,
) -> Result<(), E> {
    if rec.relayed_by.is_some() != rec.relay_evidence.is_some() {
        return Err(E::from(bad(format!(
            "landing {l}: relayed_by and relay_evidence must both be set or both unset"
        ))));
    }
    if let Err(reason) = crate::carried_records::landing_local(rec) {
        return Err(E::from(crate::carried_records::refusal(
            l,
            kinds::LANDING,
            reason,
        )));
    }
    if (rec.assurance == Assurance::Relayed) != rec.relayed_by.is_some() {
        return Err(E::from(bad(format!(
            "landing {l}: assurance is {} but the relay fields are {}",
            rec.assurance.as_str(),
            if rec.relayed_by.is_some() {
                "set"
            } else {
                "unset"
            }
        ))));
    }
    match &rec.evidence {
        Some(e) => {
            let kind = e.kind.as_str();
            match e.kind {
                EvidenceKind::Elicited if rec.assurance != Assurance::Local => {
                    return Err(E::from(bad(format!(
                        "landing {l}: evidence kind {kind} needs assurance local"
                    ))));
                }
                // D-CQMA4, D-6M0AF: the person's local answer on the card (a re-affirmation
                // card's isolated landing, or an approval in the local approver UI)
                EvidenceKind::Card
                    if rec.assurance == Assurance::Local && local_card_evidence_allowed(e) => {}
                EvidenceKind::Card | EvidenceKind::Text if rec.assurance != Assurance::Relayed => {
                    return Err(E::from(bad(format!(
                        "landing {l}: evidence kind {kind} needs assurance relayed"
                    ))));
                }
                _ => {}
            }
        }
        None if rec.assurance == Assurance::Relayed => {
            return Err(E::from(bad(format!(
                "landing {l}: a relayed landing names its evidence kind (card or text)"
            ))));
        }
        None => {}
    }
    if let Some(e) = &rec.evidence
        && e.kind == EvidenceKind::Card
        && e.card_hash.is_none()
    {
        return Err(E::from(bad(format!(
            "landing {l}: card evidence needs card_hash"
        ))));
    }
    for h in &rec.rebased_from {
        if !has_kind(kinds::LANDING, h)? {
            return Err(E::from(bad(format!(
                "landing {l}: rebased_from names {h}, which is not a landing"
            ))));
        }
    }
    if let Some(h) = &rec.approved_version
        && !has_kind(kinds::PROPOSAL, h)?
    {
        return Err(E::from(bad(format!(
            "landing {l}: approved_version {h} is not a proposal"
        ))));
    }
    Ok(())
}
