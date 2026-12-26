//! The answer (D-JV6Z8, D-ST423): one op for every item of the "needs you" queue, local or
//! relayed, bound to the version and the card the person was shown (F6).
//!
//! # The relay
//!
//! Every answer goes through the relay table ([`relay::relayed`], D-HA7YZ). A human session
//! answers as itself (`local`). An agent session answers only by relaying the person's words
//! (`relayed`). An agent session that names no `relayed_by` relays over MCP, where the session is
//! the relay; at the command line clap pairs `--relayed-by` with `--evidence`, so half a relay
//! never reaches the engine (O19). A relay's evidence is `card` (the default) or `text`;
//! `elicited` is the evidence of an answer an MCP client elicited from the person, never a
//! relay's ([`presented`]).
//!
//! # Binding (closed)
//!
//! The ref is an item ref of the closed grammar of O3 ([`is_item_ref`]), or `E_BAD_INPUT`. The
//! item must be in the person's queue now, read with no session and before the cap of
//! [`crate::pending::queue::PENDING_ITEMS_MAX`] items, so neither a snooze nor the cap hides it
//! from an answer (final review fix round 1, R2: a card a snooze brings into the first page is
//! answered as shown).
//! - A proposal ref that is no longer its proposal's latest version: `E_PROPOSAL_MOVED`, with the
//!   text of an approval of a moved version.
//! - An approval (option `approve`, or the recommended option of a list) of a proposal's latest
//!   version that has not landed, was not withdrawn and is not ready, in any spelling of its ref:
//!   `E_PROPOSAL_NOT_READY`, with the queue's readiness issues in the queue's order and no card,
//!   as every approval path refuses it (D-ME2HD).
//! - Any other ref that is not in the queue (its version moved, it was answered, it landed, or
//!   its batch is not ready and the answer is no approval): `E_ITEM_MOVED`, `<ref> changed since
//!   it was shown`. A batch that is not ready lists its issues. One exception: a `defer:P-x@n`
//!   ref of an open proposal's latest version binds its deferral card whether or not the version
//!   is ready or the card answered (D-AAQ9Z), so a refused card takes a later acceptance; every
//!   other check below applies.
//! - A relayed or presented answer passes `card_hash`. A local answer may omit it, and then
//!   binds to the version only. The one exception is a rule's own confirmation ([`RuleContext`]),
//!   which no caller's input can ask for. A decision version proposed in two views stands beside each batch with the
//!   same ref and its own card, so a `card_hash` picks the card of that ref with that hash. When
//!   no card of the ref has the hash given: `E_PROPOSAL_MOVED` for an `approve` item,
//!   `E_ITEM_MOVED` for the others. For an `approve` item the landing's freshness check runs
//!   first (D-WQVGT, RULING F1): its `E_PROPOSAL_MOVED` passes through with its `corrected`
//!   (the fresh card, `{"card": ...}`, or the fresh readiness issues and no card). An approval
//!   of a version that builds on a change canon holds only as a replay gets that
//!   `E_DEPS_MISSING` instead, and no fresh card is written (D-NV9BT).
//! - The option is one of the item's option ids, or `E_BAD_INPUT`.
//! - The item's required policy role (O10, under the live policy) holds `person`, or
//!   `E_PERMISSION`, `<person> is not in the policy role <role> for <ref>` (D-TF78H). A Later
//!   answer is never refused; an approval meets the same check in its landing.
//!
//! Each refusal of a moved item carries the item's fresh card, when the queue has one, in
//! `corrected` as `{"ref", "card_hash", "card"}` (O21).
//!
//! # Acts
//!
//! An acceptance option of an approve card (`accept_verdict:<review>:<version>`, D-JQD5X O14)
//! is in [`verdict`]: one `ANSWER` `accept_verdict`, and the version is not ready while the
//! accepted case holds.
//!
//! The batch acts, and Later on any item, are in [`batch`]. An approval lands through `land_with`
//! and writes no `ANSWER`; every other batch act writes one `ANSWER` record in a batch of its
//! own. The answer to a question is in [`question`]: a proposed decision, then its `ANSWER`;
//! only it reads `brief`, which its write cites under stable content (bwr1). The
//! answers to tensions are in [`resolve`]: an acceptance writes semantic tension versions and no
//! `ANSWER`; a dismissal writes its reviews and its `ANSWER` in one batch. The answers to a
//! re-affirmation card are in [`reaffirm`]: `Keep them suspect` writes one `ANSWER`; `They still
//! hold` lands the card's members alone, in an isolated landing that records the answer
//! (D-CQMA4). The answers to an adopt card are in [`adopt`] (D-8VJAZ): `Keep the approved pins`
//! writes one `ANSWER` with the person's reason; `Adopt the delivery` lands the delivery's pin
//! moves alone, in an isolated landing, with the person's `Adopt` `ANSWER` in its batch.
//!
//! # Presented answers
//!
//! A card the person answers in the local approver UI, or one an MCP client elicited from them,
//! goes through the same binding and dispatch as the person's own answer ([`presented`],
//! D-6M0AF): `local`, with evidence `card` or `elicited` and no relay.
pub mod adopt;
pub mod batch;
pub mod presented;
pub mod question;
pub mod reaffirm;
pub mod relay;
pub mod resolve;
pub mod verdict;

use crate::error::{E_BAD_INPUT, E_DEPS_MISSING, E_ITEM_MOVED, E_PROPOSAL_MOVED, RdyError};
use crate::gate::{
    LandInfo, landed_as, latest_version, moved, proposal_not_ready, resolve_in, withdrawn,
    withdrawn_error,
};
use crate::pending::PendingQuery;
use crate::pending::adopt::{ADOPT_REF_PREFIX, is_adopt_ref};
use crate::pending::queue::{Eligible, deferral_card, deferral_role};
use crate::pending::reaffirm::REAFFIRM_REF_PREFIX;
use crate::pending::{CARD_DEFAULT_TOKENS, CARD_MAX_TOKENS, Item, ItemKind, ItemOption};
use crate::policy::roles::{RequiredRole, holds, outside_role};
use crate::proposal_show::is_proposal_ref;
use crate::tensions::set::tension_hex;
use crate::{Rdy, ReadState, Session};
pub use presented::{
    AnsweredInView, Presentation, PresentedAnswer, answered_in_view, presented_item,
    presented_question_brief, run_presented_answer,
};
use rdy_model::{ActorRun, BlockId, EvidenceKind, Hash};
use rdy_store::{Relay, StoreError};
use relay::{MAX_QUOTE, RelayInput, relayed};
use serde::Serialize;
use serde_json::{Value, json};

/// One answer: the item's ref, the option id chosen, the card the person was shown, the
/// person's note and the relay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnswerRequest {
    /// The item ref, as the queue gives it (`P-x@n`, `D-x@v`, ...).
    pub r#ref: String,
    /// The id of the option chosen (`approve`, `reject`, `later`, `confirm`, ...).
    pub option: String,
    /// The `card_hash` of the card the person was shown. A relayed answer passes it.
    pub card_hash: Option<String>,
    /// The person's note, 1 to 2000 characters.
    pub note: Option<String>,
    pub relay: RelayInput,
    /// The briefing the answer's write cites (a `brief:` token from rdy_brief): an answer to a
    /// question whose decision goes under stable content needs one, as any write there does.
    /// Every other act writes no content and ignores it.
    pub brief: Option<String>,
}

/// What an answer did.
#[derive(Clone, Debug, Serialize)]
pub struct AnswerInfo {
    pub r#ref: String,
    /// `approve` for a landing, `accept` for an acceptance of advice, else the act of the
    /// `ANSWER` record (`reject_proposal`, `later`, `confirm`, `reject_decision`,
    /// `answer_question`, `dismiss`).
    pub act: String,
    pub option: String,
    /// The chosen option's label, from rdy's own card; for a free answer (`o0`), the note.
    pub label: String,
    /// `local`, or `relayed` when an agent relayed the person's words.
    pub assurance: &'static str,
    /// The `ANSWER` record's hash, when the act wrote one.
    pub answer: Option<String>,
    /// The landing, for an approval.
    pub landing: Option<LandInfo>,
    pub relayed_by: Option<ActorRun>,
    /// The ref of the first item left in the person's queue, if any.
    pub next: Option<String>,
}

/// An item of the queue, bound for an answer: the item as the queue shows it now, the option
/// chosen and the card hash the person was shown.
pub(crate) struct Bound {
    pub item: Item,
    pub option: ItemOption,
    pub card_hash: Option<Hash>,
}

/// Which option an answer chooses.
enum Pick<'a> {
    /// The option of this id.
    Id(&'a str),
    /// The item's recommended option.
    Recommended,
}

impl Pick<'_> {
    /// Whether the answer can approve: `approve` itself, or the recommended option.
    fn approves(&self) -> bool {
        matches!(self, Pick::Id("approve") | Pick::Recommended)
    }
}

/// What the first half of an answer did: an act other than an approval, written; or an
/// approval, prepared under the writer and not yet landed ([`Rdy::commit_answer`] lands it).
pub(crate) enum AnswerStep {
    Done(Box<AnswerInfo>),
    Approval(Box<PreparedAnswer>),
}

/// An approval answer prepared under the writer: the landing to commit and the answer's reply
/// before its `landing` and `next` are known.
pub(crate) struct PreparedAnswer {
    pub(crate) landing: crate::gate::PreparedApproval,
    pub(crate) info: AnswerInfo,
    /// The chat session whose queue gives `next` after the commit: `Some` for a single answer
    /// (the relay's `session_ref`, or none), `None` for an answer of a list, whose caller sets
    /// `next` on the last one.
    pub(crate) next_session: Option<Option<String>>,
}

/// The session an answer runs as, its relay and its evidence kind, the session that gave the
/// answer (the relaying agent's, or the person's own) and the briefing its write cites (only an
/// answer to a question reads it; a batch of recommended answers cites none). A presented answer
/// also names its source and the session that presented the card (`presented`); every other
/// answer has none.
#[derive(Clone)]
pub(crate) struct Answerer {
    pub who: Session,
    pub relay: Option<Relay>,
    /// The evidence kind the records name: a relay's `card` or `text`, a presented answer's
    /// `card` or `elicited`, else none.
    pub kind: Option<EvidenceKind>,
    pub from: Session,
    pub brief: Option<String>,
    pub presented: Option<presented::Presenter>,
    /// The rule flow this answer belongs to; none for every other answer.
    pub rule: Option<RuleContext>,
}

/// Which items an answer in a rule's flow may bind (FW-MH.rules, D-ZSRBN). Only
/// [`crate::rules::approval`] builds one, from a proposal whose receipt it checked. It reads no
/// input: no CLI flag, ctl argument or MCP parameter can name it, and it does not deserialize.
#[derive(Clone, Debug)]
pub(crate) enum RuleContext {
    /// The person's words cover the rule's own decision: a confirmation of `decision` beside
    /// `proposal`, with text evidence. No card was shown, so the record names no card.
    Text { proposal: String, decision: BlockId },
    /// The person answers a card this flow returned: any item of `proposal`, bound to its hash.
    Card { proposal: String },
}

impl RuleContext {
    /// Whether `b` is an item this context may bind.
    fn check(&self, b: &Bound) -> Result<(), RdyError> {
        let i = &b.item;
        let beside = |p: &str| i.r#ref == p || i.batch.as_deref() == Some(p);
        let fits = match self {
            RuleContext::Text { proposal, decision } => {
                i.batch.as_deref() == Some(proposal)
                    && i.kind == ItemKind::Confirm
                    && b.option.id == "confirm"
                    && i.r#ref
                        .split_once('@')
                        .is_some_and(|(id, _)| id == decision.as_str())
            }
            RuleContext::Card { proposal } => beside(proposal),
        };
        if fits {
            Ok(())
        } else {
            Err(crate::rule_types::other_flow(&i.r#ref))
        }
    }

    /// Whether the person answered with no card, in their own words.
    pub(crate) fn no_card(&self) -> bool {
        matches!(self, RuleContext::Text { .. })
    }
}

impl Rdy {
    /// Answers one item of `person`'s queue (see the module docs). `person` is the project's
    /// human actor, from the caller (O18).
    pub fn answer(
        &mut self,
        s: &Session,
        person: &str,
        req: AnswerRequest,
    ) -> Result<AnswerInfo, RdyError> {
        match self.answer_step(s, person, req)? {
            AnswerStep::Done(info) => Ok(*info),
            AnswerStep::Approval(prepared) => self.commit_answer(*prepared, &[], person),
        }
    }

    /// `answer` up to its write: every act but an approval is written (with its `next`); an
    /// approval is prepared and not landed.
    pub(crate) fn answer_step(
        &mut self,
        s: &Session,
        person: &str,
        req: AnswerRequest,
    ) -> Result<AnswerStep, RdyError> {
        let by = Answerer {
            brief: req.brief,
            ..answerer(s, person, &req.relay)?
        };
        // a re-affirmation card checks its own note: a reason for each option (D-CQMA4)
        let note = if req.r#ref.starts_with(REAFFIRM_REF_PREFIX) {
            req.note
        } else {
            note_of(req.note)?
        };
        let step = self.answer_one(
            &by,
            person,
            &req.r#ref,
            Pick::Id(&req.option),
            req.card_hash.as_deref(),
            note,
        )?;
        Ok(self.with_next(step, person, &by))
    }

    /// An answer in a rule's flow, as `by` names it, up to its write: the same binding and acts as
    /// [`Rdy::answer_step`]. `shown` is the card's hash; a rule's own confirmation has none.
    pub(crate) fn rule_answer_step(
        &mut self,
        by: &Answerer,
        person: &str,
        r: &str,
        option: &str,
        shown: Option<&str>,
    ) -> Result<AnswerStep, RdyError> {
        let step = self.answer_one(by, person, r, Pick::Id(option), shown, None)?;
        Ok(self.with_next(step, person, by))
    }

    /// `step` with the next item of the queue: now for an act that wrote, after the commit for an
    /// approval.
    fn with_next(&self, step: AnswerStep, person: &str, by: &Answerer) -> AnswerStep {
        match step {
            AnswerStep::Done(mut info) => {
                info.next = next_of(&self.read(), person, by);
                AnswerStep::Done(info)
            }
            AnswerStep::Approval(mut prepared) => {
                prepared.next_session = Some(session_ref_of(by));
                AnswerStep::Approval(prepared)
            }
        }
    }

    /// Lands the approval `prepared` holds, with `signatures` of its landing in the same batch,
    /// and completes its reply: the landing, and `next` for a single answer.
    pub(crate) fn commit_answer(
        &mut self,
        prepared: PreparedAnswer,
        signatures: &[rdy_model::signature::Signature],
        person: &str,
    ) -> Result<AnswerInfo, RdyError> {
        let PreparedAnswer {
            landing,
            mut info,
            next_session,
        } = prepared;
        info.landing = Some(self.commit_landing(landing, signatures)?);
        if let Some(session_ref) = next_session {
            info.next = next_in(&self.read(), person, session_ref);
        }
        Ok(info)
    }

    /// Answers each of `refs` with its recommended option, in the given order, each bound to its
    /// own card hash (`card_hashes`, one a ref; none for a local answer) and with the same relay.
    /// Each answer is its own record (p-E975A). It stops at the first refusal: the error's
    /// `corrected` then lists, under `done`, the answers given before it.
    ///
    /// Content removal is never approved in a batch (D-CC90E: "never under a policy"). Before it
    /// answers anything, the call resolves every proposal ref of `refs` to the version it names,
    /// whether or not that version is ready, latest or in the queue, and reads its changes: if
    /// any carries a removal request, the whole call is `E_REDACTION_HUMAN` and nothing is
    /// answered or landed, wherever the ref stands in the list. The refusal never depends on the
    /// card: `corrected` holds the queue's card of that proposal only when one renders within
    /// [`CARD_MAX_TOKENS`].
    ///
    /// D-F7FGR: then every ref is resolved against one read of the queue, and each whose card has
    /// no recommended option is named in one `E_BAD_INPUT` refusal, before anything is answered
    /// ([`Rdy::recommended_answerer`]). The answers after it keep their order and refusals.
    pub fn answer_all_recommended(
        &mut self,
        s: &Session,
        person: &str,
        refs: &[String],
        card_hashes: &[String],
        relay: RelayInput,
    ) -> Result<Vec<AnswerInfo>, RdyError> {
        let by = self.recommended_answerer(s, person, refs, card_hashes, &relay)?;
        let mut done: Vec<AnswerInfo> = vec![];
        for (n, r) in refs.iter().enumerate() {
            let shown = card_hashes.get(n).map(String::as_str);
            let one = self
                .recommended_step(&by, person, r, shown)
                .and_then(|step| match step {
                    AnswerStep::Done(info) => Ok(*info),
                    AnswerStep::Approval(prepared) => self.commit_answer(*prepared, &[], person),
                });
            match one {
                Ok(info) => done.push(info),
                Err(e) => return Err(with_done(e, &done)),
            }
        }
        if let Some(last) = done.last_mut() {
            last.next = next_of(&self.read(), person, &by);
        }
        Ok(done)
    }

    /// The checks `answer_all_recommended` makes before it answers anything: one card hash for
    /// each ref (or none), the relay table, the removal pre-scan (D-CC90E: a list that holds a
    /// removal is `E_REDACTION_HUMAN` as a whole), the bounds of the list (O8:
    /// [`ALL_RECOMMENDED_MAX_REFS`] refs and [`ALL_RECOMMENDED_MAX_BYTES`] bytes of refs) and the
    /// pre-scan of recommendations (D-F7FGR, [`unrecommended_refs`]): a list that names a card
    /// with no recommended option (a question that recommends none, a deferral, re-affirmation or
    /// adopt card, D-AAQ9Z, D-CQMA4; an approve card under an open check verdict or a
    /// Recommendation cause, D-91DEW, D-3N83P) is `E_BAD_INPUT` as a whole, and names each such
    /// ref. Returns the answerer of every item.
    pub(crate) fn recommended_answerer(
        &self,
        s: &Session,
        person: &str,
        refs: &[String],
        card_hashes: &[String],
        relay: &RelayInput,
    ) -> Result<Answerer, RdyError> {
        if !card_hashes.is_empty() && card_hashes.len() != refs.len() {
            return Err(RdyError::new(
                E_BAD_INPUT,
                format!(
                    "{} refs and {} card hashes: give one card hash for each ref",
                    refs.len(),
                    card_hashes.len()
                ),
                "pass the card_hash of each card, in the order of the refs",
            ));
        }
        let by = answerer(s, person, relay)?;
        let st = self.read();
        if let Some(r) = removal_ref(&st, refs)? {
            let e = RdyError::from(StoreError::RedactionHuman);
            return Err(match removal_card(&st, person, r) {
                Some(item) => e.with_corrected(card_of(&item)),
                None => e,
            });
        }
        // O8: the list's bounds, before the pre-scan reads the queue for it
        recommended_bounds(refs)?;
        // D-F7FGR: every ref whose card has no recommended option, named at once
        match unrecommended_refs(&st, person, refs, card_hashes)?.as_slice() {
            [] => Ok(by),
            [r] => Err(RdyError::new(
                E_BAD_INPUT,
                format!("{r} has no recommended option"),
                "answer it on its own",
            )),
            many => Err(RdyError::new(
                E_BAD_INPUT,
                format!("{} have no recommended option", many.join(", ")),
                "answer each item on its own",
            )),
        }
    }

    /// One item of a list of recommended answers, up to its write: an approval is prepared,
    /// every other act written. `next` is left to the caller.
    pub(crate) fn recommended_step(
        &mut self,
        by: &Answerer,
        person: &str,
        r: &str,
        shown: Option<&str>,
    ) -> Result<AnswerStep, RdyError> {
        self.answer_one(by, person, r, Pick::Recommended, shown, None)
    }

    fn answer_one(
        &mut self,
        by: &Answerer,
        person: &str,
        r: &str,
        pick: Pick<'_>,
        shown: Option<&str>,
        note: Option<String>,
    ) -> Result<AnswerStep, RdyError> {
        let bound = self.bound(by, person, r, pick, shown)?;
        self.dispatch(by, person, bound, note)
    }

    /// The item `r` of `person`'s queue, bound for `by`'s answer (see the module docs).
    fn bound(
        &mut self,
        by: &Answerer,
        person: &str,
        r: &str,
        pick: Pick<'_>,
        shown: Option<&str>,
    ) -> Result<Bound, RdyError> {
        // a relayed answer names its card, but for a rule's own confirmation, which showed none
        let needs_card = by.relay.is_some() && !by.rule.as_ref().is_some_and(RuleContext::no_card);
        let approving = pick.approves();
        match bind(&self.read(), person, r, shown, needs_card, pick)? {
            Binding::Bound(b) => {
                if let Some(rule) = &by.rule {
                    rule.check(&b)?;
                }
                Ok(*b)
            }
            // RULING F1: the person saw another card of the approval; when the landing's
            // freshness check fails, its refusal (with the fresh card) passes through. An
            // approval also gets the refusal of D-NV9BT here
            Binding::ShownMoved(e) => Err(match self.check_fresh(r) {
                Err(f) if f.code == E_PROPOSAL_MOVED => f,
                Err(f) if approving && f.code == E_DEPS_MISSING => f,
                _ => e,
            }),
        }
    }

    /// Runs the act of the bound item and option (see the module docs, Acts).
    fn dispatch(
        &mut self,
        by: &Answerer,
        person: &str,
        bound: Bound,
        note: Option<String>,
    ) -> Result<AnswerStep, RdyError> {
        // D-JQD5X, O14: an acceptance option of an approve card, before the batch acts
        if bound.item.kind == ItemKind::Approve && verdict::is_accept(&bound.option.id) {
            return verdict::act(self, by, bound, note).map(|i| AnswerStep::Done(Box::new(i)));
        }
        match (bound.item.kind, bound.option.id.as_str()) {
            (_, "later") | (ItemKind::Approve | ItemKind::Confirm | ItemKind::Defer, _) => {
                batch::act(self, by, bound, note)
            }
            (ItemKind::Adopt, _) => adopt::act(self, by, bound, note),
            (ItemKind::Answer, _) => {
                question::act(self, by, person, bound, note).map(|i| AnswerStep::Done(Box::new(i)))
            }
            (ItemKind::Resolve, _) => {
                resolve::act(self, by, bound, note).map(|i| AnswerStep::Done(Box::new(i)))
            }
            (ItemKind::Reaffirm, _) => reaffirm::act(self, by, bound, note),
        }
    }
}

/// The first of `refs` that names a proposal version carrying a removal request (D-CC90E). It
/// reads only, and resolves each proposal ref itself, so neither readiness nor a later version
/// hides a removal request. A ref that does not resolve is left to its own answer, in its turn.
fn removal_ref<'a>(st: &ReadState, refs: &'a [String]) -> Result<Option<&'a str>, RdyError> {
    let reader = st.reader();
    for r in refs {
        if !(r.contains('@') && is_proposal_ref(r)) {
            continue;
        }
        let Ok(pref) = resolve_in(st, r) else {
            continue;
        };
        for h in &reader.proposal(&pref.version)?.changes {
            if reader.redaction_for_carrier(h)?.is_some() {
                return Ok(Some(r));
            }
        }
    }
    Ok(None)
}

/// The most refs one list of recommended answers takes (O8).
pub const ALL_RECOMMENDED_MAX_REFS: usize = 1000;
/// The most bytes the refs of one list of recommended answers hold in all, as UTF-8 (O8).
pub const ALL_RECOMMENDED_MAX_BYTES: usize = 1_048_576;

/// O8: `refs` holds at most [`ALL_RECOMMENDED_MAX_REFS`] refs and
/// [`ALL_RECOMMENDED_MAX_BYTES`] bytes in all, or `E_BAD_INPUT`. It allocates nothing.
fn recommended_bounds(refs: &[String]) -> Result<(), RdyError> {
    const FIX: &str = "send fewer refs";
    if refs.len() > ALL_RECOMMENDED_MAX_REFS {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("all_recommended takes at most {ALL_RECOMMENDED_MAX_REFS} refs"),
            FIX,
        ));
    }
    let mut bytes: usize = 0;
    for r in refs {
        bytes = bytes
            .checked_add(r.len())
            .filter(|b| *b <= ALL_RECOMMENDED_MAX_BYTES)
            .ok_or_else(|| {
                RdyError::new(
                    E_BAD_INPUT,
                    format!("all_recommended refs exceed {ALL_RECOMMENDED_MAX_BYTES} bytes"),
                    FIX,
                )
            })?;
    }
    Ok(())
}

/// D-F7FGR: each of `refs` whose card has no recommended option, once, in the order the list
/// first names it. The cards are read once, from `person`'s complete eligible queue before the
/// cap, as an answer binds them ([`locate`]): a deferral ref also binds its card outside the
/// queue. A ref names the card with the hash shown (`card_hashes`, one a ref), else its first
/// card, the one the queue shows now: a card with no recommended option is refused before its
/// hash is read. A ref outside the grammar, or one the queue does not hold, is left to its own
/// answer, in its turn, with its own refusal; the one exception is the latest open version of a
/// proposal whose approve card would show an open check verdict or a Recommendation cause
/// ([`open_hold`]), which has no recommended option whether or not it is ready. It reads only.
/// The caller bounds `refs` first ([`recommended_bounds`]).
fn unrecommended_refs<'a>(
    st: &ReadState,
    person: &str,
    refs: &'a [String],
    card_hashes: &[String],
) -> Result<Vec<&'a str>, RdyError> {
    let q = st.eligible(&PendingQuery {
        person: person.to_string(),
        session_ref: None,
        max_tokens: CARD_MAX_TOKENS,
    })?;
    let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut out = vec![];
    for (n, r) in refs.iter().enumerate() {
        if !is_item_ref(r) || !seen.insert(r.as_str()) {
            continue;
        }
        let mut cards = q.items_of(r)?;
        if cards.is_empty()
            && let Some(card) = deferral_card(st, r)?
        {
            cards.push(card);
        }
        let shown = card_hashes
            .get(n)
            .and_then(|h| h.parse::<Hash>().ok())
            .map(|h| h.to_string());
        let card = shown
            .and_then(|h| cards.iter().find(|c| c.card_hash == h))
            .or(cards.first());
        let none = match card {
            Some(c) => c.options.iter().all(|o| o.recommended.is_none()),
            None => open_hold(st, r)?,
        };
        if none {
            out.push(r.as_str());
        }
    }
    Ok(out)
}

/// Whether `r` names the latest version of a proposal whose approve card shows a concern or fail
/// check verdict that no person accepted (D-91DEW, [`crate::check::verdicts::open_hold`]), or a
/// `Recommendation` cause (D-3N83P): its card recommends no option. A ref that does not resolve,
/// or names a version that is not the latest or that landed, is no such ref. It reads only.
fn open_hold(st: &ReadState, r: &str) -> Result<bool, RdyError> {
    use crate::check::verdicts::{matching_verdicts, open_hold};
    if !(r.contains('@') && is_proposal_ref(r)) {
        return Ok(false);
    }
    let Ok(pref) = resolve_in(st, r) else {
        return Ok(false);
    };
    if latest_version(st, &pref.stable)? != pref.version {
        return Ok(false);
    }
    let p = st.reader().proposal(&pref.version)?;
    if landed_as(st, &p)?.is_some() {
        return Ok(false);
    }
    let verdicts = matching_verdicts(st, &pref, &p)?;
    if open_hold(st, &pref, &verdicts)? {
        return Ok(true);
    }
    Ok(matches!(
        crate::pending::queue::recommendation_fact(st, &pref, &p),
        Ok(Some(_))
    ))
}

/// The queue's card of the proposal `r` names (its own version, else the version that stands
/// there now), when it renders within [`CARD_MAX_TOKENS`]. It only decorates a refusal, so any
/// error gives none.
fn removal_card(st: &ReadState, person: &str, r: &str) -> Option<Item> {
    let q = st
        .eligible(&PendingQuery {
            person: person.to_string(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .ok()?;
    match q.items_of(r).ok()?.into_iter().next() {
        Some(item) => Some(item),
        None => fresh(&q, r).ok().flatten(),
    }
}

/// The relay table for `s`, and the evidence kind a relay records.
fn answerer(s: &Session, person: &str, r: &RelayInput) -> Result<Answerer, RdyError> {
    // an agent that names no relayed_by relays over MCP: the session is the relay
    let implicit = !s.is_human() && r.relayed_by.is_none();
    let (who, relay) = relayed(s, person, r, implicit).map_err(|e| e.error())?;
    let kind = match (&relay, r.kind) {
        (None, _) => None,
        (Some(_), None | Some(EvidenceKind::Card)) => Some(EvidenceKind::Card),
        (Some(_), Some(EvidenceKind::Text)) => Some(EvidenceKind::Text),
        (Some(_), Some(EvidenceKind::Elicited)) => {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "a relayed answer's evidence is card or text",
                "pass kind card for an answer on the card, or text for the person's own words",
            ));
        }
    };
    Ok(Answerer {
        who,
        relay,
        kind,
        from: s.clone(),
        brief: None,
        presented: None,
        rule: None,
    })
}

/// The answerer of an answer in a rule's flow: the relay table, then the person's exact words in
/// its record, as [`crate::rules`] keeps them. Evidence that is only blank never gets here.
pub(crate) fn rule_answerer(
    s: &Session,
    person: &str,
    input: &RelayInput,
    rule: RuleContext,
) -> Result<Answerer, RdyError> {
    let mut by = answerer(s, person, input)?;
    if let Some(relay) = &mut by.relay {
        relay.evidence.quoted = input.evidence.clone().unwrap_or_default();
        relay.evidence.question.clone_from(&input.question);
        if let Some(session_ref) = &input.session_ref {
            relay.evidence.session_ref.clone_from(session_ref);
        }
    }
    by.rule = Some(rule);
    Ok(by)
}

/// The note, trimmed: none when blank, refused past [`MAX_QUOTE`] characters.
fn note_of(note: Option<String>) -> Result<Option<String>, RdyError> {
    let Some(note) = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if note.chars().count() > MAX_QUOTE {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("a note takes at most {MAX_QUOTE} characters"),
            "keep the person's note short",
        ));
    }
    Ok(Some(note))
}

/// What [`bind`] found for an item ref.
enum Binding {
    Bound(Box<Bound>),
    /// An approve card of the ref stands, but none with the hash shown: the refusal it gets
    /// when the landing's freshness check passes (`E_PROPOSAL_MOVED`, with the queue's card).
    ShownMoved(RdyError),
}

/// What [`locate`] found: the card of the ref with the hash shown (or the first card of the ref,
/// with none), and the item's required policy role.
struct Found {
    item: Item,
    card_hash: Option<Hash>,
    role: Option<RequiredRole>,
}

/// What [`locate`] found for an item ref.
enum Located {
    Found(Box<Found>),
    /// An approve card of the ref stands, but none with the hash shown (see [`Binding`]).
    ShownMoved(RdyError),
}

/// The card of item ref `r` in `person`'s complete eligible queue: read with no session and
/// before the display cap, never by title (see the module docs). It checks the ref's grammar,
/// the hash shown (a relayed answer must give one) and that a card of the ref has that hash;
/// `approving` gives the refusal of an approval when no card of the ref stands. It reads only.
fn locate(
    st: &ReadState,
    person: &str,
    r: &str,
    shown: Option<&str>,
    relayed: bool,
    approving: bool,
) -> Result<Located, RdyError> {
    if !is_item_ref(r) {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("{r} is not an item ref"),
            "pass an item ref as rdy_pending gives it: P-<id>@<n>, <D-id>@<version>, <Q-id>@<version>, advice:P-<id>@<n> or a tension id",
        ));
    }
    let q = st.eligible(&PendingQuery {
        person: person.to_string(),
        session_ref: None,
        max_tokens: CARD_MAX_TOKENS,
    })?;
    let mut cards = q.items_of(r)?;
    let in_queue = !cards.is_empty();
    // D-AAQ9Z: an explicit deferral ref of the current version binds its card outside the ready
    // queue too, so a refused card takes a later answer (the latest answer wins)
    if cards.is_empty()
        && let Some(card) = deferral_card(st, r)?
    {
        cards.push(card);
    }
    let Some(first) = cards.first() else {
        return Err(gone(st, &q, r, approving)?);
    };
    let card_hash = match shown {
        Some(h) => Some(h.parse::<Hash>().map_err(|_| {
            RdyError::new(
                E_BAD_INPUT,
                format!("card_hash {h} is not a hash"),
                "pass the card_hash rdy_pending gave with the card",
            )
        })?),
        None if relayed => {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "a relayed answer names the card the person was shown",
                "pass the card_hash rdy_pending gave with the card",
            ));
        }
        None => None,
    };
    // the card of ref r with the hash shown: a decision version beside two batches has two
    let item = match card_hash.map(|h| h.to_string()) {
        None => first,
        Some(h) => match cards.iter().find(|i| i.card_hash == h) {
            Some(item) => item,
            None if first.kind == ItemKind::Approve => {
                return Ok(Located::ShownMoved(
                    changed(E_PROPOSAL_MOVED, r).with_corrected(card_of(first)),
                ));
            }
            None => return Err(changed(E_ITEM_MOVED, r).with_corrected(card_of(first))),
        },
    };
    let role = if in_queue {
        q.role_of(item).cloned()
    } else {
        deferral_role(st, item)?
    };
    Ok(Located::Found(Box::new(Found {
        item: item.clone(),
        card_hash,
        role,
    })))
}

/// The item `r` of `person`'s queue, bound (see the module docs).
fn bind(
    st: &ReadState,
    person: &str,
    r: &str,
    shown: Option<&str>,
    relayed: bool,
    pick: Pick<'_>,
) -> Result<Binding, RdyError> {
    let approving = pick.approves();
    let Found {
        item,
        card_hash,
        role,
    } = match locate(st, person, r, shown, relayed, approving)? {
        Located::Found(f) => *f,
        Located::ShownMoved(e) => return Ok(Binding::ShownMoved(e)),
    };
    let option = match pick {
        // a free answer to a question: the person's own words, in the note
        Pick::Id(id) if id == question::FREE && item.kind == ItemKind::Answer => question::free(),
        Pick::Id(id) => item
            .options
            .iter()
            .find(|o| o.id == id)
            .ok_or_else(|| {
                RdyError::new(
                    E_BAD_INPUT,
                    format!("{id} is not an option of {r}"),
                    option_fix(&item),
                )
            })?
            .clone(),
        Pick::Recommended => item
            .options
            .iter()
            .find(|o| o.recommended.is_some())
            .ok_or_else(|| {
                RdyError::new(
                    E_BAD_INPUT,
                    format!("{r} has no recommended option"),
                    "answer it on its own",
                )
            })?
            .clone(),
    };
    // D-TF78H, O10: an answer from a person outside the item's required policy role is refused,
    // except Later; an approval meets the same check in its landing (`prepare_landing`)
    if option.id != "later"
        && !(item.kind == ItemKind::Approve && option.id == "approve")
        && let Some(role) = &role
        && !holds(role, person)
    {
        return Err(outside_role(person, role, &item.r#ref));
    }
    Ok(Binding::Bound(Box::new(Bound {
        item,
        option,
        card_hash,
    })))
}

/// Whether `r` is an item ref (O3, closed): `P-<id>@<n>` (an approval), `<block id>@<version
/// short>` (a decision's confirm or a question's answer: the 12 lowercase hex digits of the
/// block's version), `advice:P-<id>@<n>` (a version's advised tensions), `defer:P-<id>@<n>` (a
/// version's deferral card, an explicit version only), `reaffirm:<block id>@<version short>` (a
/// re-affirmation card: its cause and the first 12 lowercase hex digits of the cause's version),
/// `adopt:<repo>@<entry short>` (an adopt card: the repo's 32 hex digits and the entry's first
/// 12) or a tension id (`tn-` and 6 to 64 hex digits, or the hex alone). The refs of relayed acts
/// that are not items (`tag:`, `own:`, `stale:`, `propose:`) are not item refs.
pub fn is_item_ref(r: &str) -> bool {
    let proposal_version = |p: &str| p.contains('@') && is_proposal_ref(p);
    let block_version = |p: &str| {
        p.split_once('@').is_some_and(|(id, v)| {
            BlockId::parse(id).is_ok()
                && v.len() == 12
                && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    };
    if let Some(p) = r.strip_prefix("defer:") {
        return proposal_version(p);
    }
    if let Some(p) = r.strip_prefix(REAFFIRM_REF_PREFIX) {
        return block_version(p);
    }
    if r.starts_with(ADOPT_REF_PREFIX) {
        return is_adopt_ref(r);
    }
    match r.strip_prefix("advice:") {
        Some(p) => proposal_version(p),
        None => proposal_version(r) || block_version(r) || tension_hex(r).is_some(),
    }
}

/// The refusal of `r`, which is not in the queue `q`: a proposal version that is not its
/// latest is `E_PROPOSAL_MOVED`; a latest version that has not landed and that a close of its
/// view withdrew is `E_VIEW_CLOSED` (D-K0SS1), with no fresh card (the queue has none); an
/// approval (`approving`) of a latest version that has not landed and that the queue lists as
/// not ready, by its canonical ref, is `E_PROPOSAL_NOT_READY` with the queue's issues and no
/// card (D-ME2HD); anything else, an `advice:` ref of a withdrawn version too (R3), a rejection
/// or a Later of a version that is not ready, and a version a `reject_proposal` answer took out,
/// is `E_ITEM_MOVED`. `E_PROPOSAL_MOVED` and `E_ITEM_MOVED` carry the fresh card when the queue
/// has one, and a batch that is not ready lists its issues.
fn gone(st: &ReadState, q: &Eligible, r: &str, approving: bool) -> Result<RdyError, RdyError> {
    let mut e = None;
    if is_proposal_ref(r) {
        let pref = resolve_in(st, r)?;
        let latest = latest_version(st, &pref.stable)?;
        let p = st.reader().proposal(&pref.version)?;
        if latest != pref.version {
            e = Some(moved(st, &pref, &latest, &p.view)?);
        } else if landed_as(st, &p)?.is_none() {
            if withdrawn(st, &pref.version, &p)? {
                return Ok(withdrawn_error(&pref, &p.view));
            }
            let canonical = pref.to_string();
            if approving && let Some(n) = q.not_ready.iter().find(|n| n.r#ref == canonical) {
                return Ok(proposal_not_ready(&pref, n.issues.clone()));
            }
        }
    }
    let mut e = e.unwrap_or_else(|| changed(E_ITEM_MOVED, r));
    if let Some(n) = q.not_ready.iter().find(|n| n.r#ref == r) {
        e.issues.clone_from(&n.issues);
    }
    Ok(match fresh(q, r)? {
        Some(i) => e.with_corrected(card_of(&i)),
        None => e,
    })
}

/// The item of the queue that stands where `r` stood: the same proposal, decision or question,
/// at another version (the ref up to its `@`).
fn fresh(q: &Eligible, r: &str) -> Result<Option<Item>, RdyError> {
    let key = match r.rfind('@') {
        Some(at) => r[..=at].to_string(),
        None => format!("{r}@"),
    };
    q.first_with_prefix(&key)
}

pub(crate) fn changed(code: &'static str, r: &str) -> RdyError {
    RdyError::new(
        code,
        format!("{r} changed since it was shown"),
        FRESH_CARD_HINT,
    )
}

/// The fix of an answer to a card that changed since the person saw it.
pub(crate) const FRESH_CARD_HINT: &str = "when corrected holds the fresh card and its facts and Exceptions match the card the person saw, relay the same words once with its card_hash; otherwise show the person the fresh card and ask again. Read rdy_pending again before you answer the next card";

/// The fix of an answer whose option the card does not hold: the options the card shows now, in
/// display order, each as `{id} ({label})` (an acceptance option of an approve card too), and how
/// the answer is made.
pub fn option_fix(item: &Item) -> String {
    let (list, more) = crate::error::fix_list(
        item.options
            .iter()
            .map(|o| format!("{} ({})", o.id, o.label)),
        item.options.len(),
    );
    format!(
        "this {} card takes: {list}. Copy an option id from the current card; put the person's exact words in evidence.{more}",
        item.kind.word()
    )
}

/// The labels the card shows, in order.
pub(crate) fn labels(i: &Item) -> Vec<String> {
    i.options.iter().map(|o| o.label.clone()).collect()
}

/// `local`, or `relayed` with a relay.
pub(crate) fn assurance(relay: &Option<Relay>) -> &'static str {
    if relay.is_some() { "relayed" } else { "local" }
}

/// Writes the answer `a` in a batch of its own and publishes it (`Delta::Seq`, O14).
pub(crate) fn put_alone(r: &mut Rdy, a: &rdy_model::Answer) -> Result<Hash, RdyError> {
    // a refusal means rdy built an answer the store's rules reject: a bug, not bad input
    let h = r.store_mut().put_answer(a).map_err(internal)?;
    r.publish(crate::Delta::Seq)?;
    Ok(h)
}

/// A store error as the answer reports it: a refusal is a bug in rdy.
pub(crate) fn internal(e: rdy_store::StoreError) -> RdyError {
    match e {
        rdy_store::StoreError::Refused(message) => RdyError::new(
            crate::error::E_INTERNAL,
            message,
            "report this as a bug in rdy",
        ),
        e => e.into(),
    }
}

/// An item's card as a refusal carries it (O21).
pub(crate) fn card_of(i: &Item) -> Value {
    json!({"ref": i.r#ref, "card_hash": i.card_hash, "card": i.card})
}

/// `e`, with the answers given before it under `done` in `corrected`.
pub(crate) fn with_done(mut e: RdyError, done: &[AnswerInfo]) -> RdyError {
    let done = serde_json::to_value(done).unwrap_or(Value::Null);
    match &mut e.corrected {
        Some(Value::Object(m)) => {
            m.insert("done".into(), done);
        }
        _ => e.corrected = Some(json!({ "done": done })),
    }
    e
}

/// The first item of `person`'s queue after an answer, as the relay's chat session sees it.
pub(crate) fn next_of(st: &ReadState, person: &str, by: &Answerer) -> Option<String> {
    next_in(st, person, session_ref_of(by))
}

/// The chat session of `by`: its relay's `session_ref`, or for a local elicited answer the
/// caller's run (the session a local elicited Later snoozes, D-WPE4R).
fn session_ref_of(by: &Answerer) -> Option<String> {
    if let Some(r) = &by.relay {
        return Some(r.evidence.session_ref.clone());
    }
    by.presented
        .as_ref()
        .filter(|p| p.source == presented::Presentation::Elicited)
        .and_then(|p| p.caller.run.clone())
}

/// The first item of `person`'s queue as chat session `session_ref` sees it.
fn next_in(st: &ReadState, person: &str, session_ref: Option<String>) -> Option<String> {
    let q = st
        .pending(&PendingQuery {
            person: person.to_string(),
            session_ref,
            max_tokens: CARD_DEFAULT_TOKENS,
        })
        .ok()?;
    q.items.first().map(|i| i.r#ref.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pending::{ItemKind, ItemOption};
    use rdy_model::Role;
    use std::collections::BTreeMap;

    /// An adopt item as the queue will hold it, and its `option`.
    fn adopt_bound(option: &str) -> Bound {
        let card_option = |id: &str| ItemOption {
            id: id.to_string(),
            label: id.to_string(),
            consequences: vec![],
            recommended: None,
        };
        Bound {
            item: Item {
                r#ref: format!("adopt:{}@{}", "7".repeat(32), "a".repeat(12)),
                kind: ItemKind::Adopt,
                title: "Adopt the delivery".into(),
                why: String::new(),
                blocking: false,
                summary: None,
                summary_by: None,
                facts: vec![],
                members: vec![],
                options: vec![
                    card_option("adopt"),
                    card_option("keep"),
                    card_option("later"),
                ],
                raised_by: String::new(),
                raised_at: String::new(),
                age: String::new(),
                batch: None,
                exception: None,
                card: String::new(),
                card_hash: String::new(),
                removal: None,
                removal_reports: BTreeMap::new(),
                plan_binding: None,
                check_verdicts: vec![],
                exceptions: None,
                base_status: None,
                answered: None,
                assessment_binding: None,
            },
            option: card_option(option),
            card_hash: None,
        }
    }

    /// rpl20: the answers to an adopt card go to its own acts. A keep with no reason, and an
    /// adopt of a card that binds no delivery, are refused with no write.
    #[test]
    fn rpl20_adopt_answers_dispatch_to_their_own_acts() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
        let s = Session::human("human:qa".into(), Role::Approver).unwrap();
        let by = answerer(&s, "human:qa", &RelayInput::default()).unwrap();
        let before = r.read().seq();
        let refused = |r: &mut Rdy, option: &str, note: Option<&str>| match r.dispatch(
            &by,
            "human:qa",
            adopt_bound(option),
            note.map(str::to_string),
        ) {
            Err(e) => e,
            Ok(_) => panic!("{option} wrote"),
        };
        let e = refused(&mut r, "keep", None);
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            (
                E_BAD_INPUT,
                "Keep the approved pins needs a note",
                "pass note with a reason of 1 to 2000 characters"
            )
        );
        let e = refused(&mut r, "adopt", None);
        assert_eq!(e.code, crate::error::E_INTERNAL, "{e:?}");
        assert_eq!(r.read().seq(), before, "nothing was written");
    }
}
