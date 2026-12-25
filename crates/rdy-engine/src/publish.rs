//! Publishing read states and the event bus: what every write runs after it lands.

use crate::config::site_identity;
use crate::handle::EpochCaches;
use crate::read_state::memo::{LandingInputs, ReadMemo};
use crate::read_state::{self, CoordHeads, Entry, InflightCell, StateRules};
use crate::semantic::state::SemanticState;
use crate::tensions::set::{CarryStep, TensionCell};
use crate::{Delta, Event, Rdy, RdyError, ReadState, events, transitions};
use rdy_model::{Hash, Op, Tag, Verdict};
use rdy_store::segment::Location;
use rdy_store::transition::{Cause, TransitionsV1};
use rdy_store::{StoreError, StoreReader, kinds};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};

/// The prefixes of the refs a proposal's own records move, which no landing detection reads
/// (`Rdy::batch_keeps_landing`).
const LANDING_UNREAD_REFS: [&str; 5] = [
    "proposal/",
    "open/",
    rdy_store::plan::PLAN_REF,
    rdy_store::ANSWER_REF,
    rdy_store::PENDING_REF,
];

/// What the next state must read as the state before did for the first batch's step to carry
/// (`Rdy::step_holds`).
enum StepGate {
    /// The same foreign state.
    Foreign,
    /// The same foreign state and alternative sets' members.
    Alt,
    /// A fast forward of canon from this head (`Rdy::forward_holds`).
    Forward(Hash),
}

impl Rdy {
    /// Publishes the state after a write (snap1), re-reading what `delta` names and carrying the
    /// rest over from the current state. Every write calls it before returning `Ok`. If reading
    /// fails, the published state holds the error, every read of it returns that error, and the
    /// next publish re-reads everything; the error is returned too.
    ///
    /// Then, while the write's batch is still open, it logs how the write moved the open tensions and the suspects (plan M2e2, founder decision C) as the batch's last frame, and seals the batch: one sync. Only then is the state stored and the batch's events emitted, so a replay sends the same events. A raw write through store_mut() joins the open batch; the next publish or seal_open seals it.
    ///
    /// A batch whose events cannot be read is not the write's failure (the write is durable): its
    /// error is recorded in `last_emit_error` and the batch counts as emitted, so a later batch
    /// never masks it; a replay over it returns the same error. A failed seal is the write's
    /// failure (the store is poisoned until reopen).
    pub(crate) fn publish(&mut self, delta: Delta) -> Result<(), RdyError> {
        self.publish_logging(delta).map(drop)
    }

    /// `publish`, returning how many moves the sealed batch logged.
    fn publish_logging(&mut self, delta: Delta) -> Result<usize, RdyError> {
        self.publish_carrying(delta, None)
    }

    /// `publish_logging`; with `forward`, a full publish after a fast forward of canon (see
    /// [`Rdy::publish_fast_forward`]) whose tension set may carry from the logged state's.
    fn publish_carrying(
        &mut self,
        delta: Delta,
        forward: Option<(Hash, Vec<Op>)>,
    ) -> Result<usize, RdyError> {
        if matches!(delta, Delta::Full) && self.full_publish_panics > 0 {
            self.full_publish_panics -= 1;
            panic!("test hook: a full publish panics");
        }
        let recheck = self.recheck.take();
        let seed = self.commit_seed.take();
        let prev = self.state.load_full();
        // a state that holds an error has nothing to carry over
        let delta = if prev.error.is_some() {
            Delta::Full
        } else {
            delta
        };
        // D-77GYQ: the first batch after open may log its moves around the step it carries
        let step = match self.logged {
            None => self.first_step(&delta, forward.as_ref()),
            Some(_) => None,
        };
        let built = self
            .next_state(&prev, delta, seed.as_ref())
            .map(|mut next| {
                // a check that cannot read what it compares carries nothing: the set is built
                if let Some((from, ops)) = forward
                    && let Ok(Some(cell)) = self.forward_tensions(&next, from, ops)
                {
                    next.tensions = cell;
                }
                next
            });
        match built {
            Ok(mut next) => {
                let step = step.and_then(|s| self.step_holds(&prev, &next, s));
                let logged = self.seal_with_moves(&prev, &next, recheck, step.as_ref())?;
                (next.seq, next.features) = read_state::log_end_features(&self.store);
                let next = Arc::new(next);
                let n = match logged {
                    Some(n) => {
                        self.logged = Some(Arc::clone(&next));
                        self.stamp_baseline();
                        n
                    }
                    None => 0,
                };
                self.state.store(next);
                self.emit_last_batch();
                Ok(n)
            }
            Err(e) => {
                // with no state the moves cannot be computed: the batch is sealed without them,
                // and the next batch that computes logs every move since `logged`
                let sealed = self.store.seal(vec![]);
                let (seq, features) = read_state::log_end_features(&self.store);
                self.state.store(Arc::new(ReadState {
                    seq,
                    features,
                    check_records: crate::read_state::check_records(&self.store),
                    canon_head: prev.canon_head,
                    canon: Arc::clone(&prev.canon),
                    views: prev.views.clone(),
                    tags: Arc::clone(&prev.tags),
                    pack: Arc::clone(&self.pack),
                    areas: Arc::clone(&self.areas),
                    rules: StateRules::Loaded(Arc::clone(&self.rules)),
                    root: Arc::clone(&prev.root),
                    reads_files: prev.reads_files,
                    explicit_base: prev.explicit_base,
                    name: Arc::clone(&prev.name),
                    description: prev.description.clone(),
                    require_up_to_date: prev.require_up_to_date,
                    idle_days: prev.idle_days,
                    coverage_target: prev.coverage_target,
                    coverage_gate: prev.coverage_gate,
                    propose_cadence: prev.propose_cadence,
                    propose_changes: prev.propose_changes,
                    decisions_home: prev.decisions_home.clone(),
                    site_base_path: prev.site_base_path.clone(),
                    reader: self.store.reader(),
                    as_of: Arc::clone(&self.as_of),
                    vpos: Arc::clone(&self.vpos),
                    proposal_touched: Arc::clone(&self.proposal_touched),
                    canon_step_cache: Arc::clone(&self.canon_step_cache),
                    inflight_cell: Arc::clone(&prev.inflight_cell),
                    coord_heads: Arc::clone(&prev.coord_heads),
                    foreign: Arc::clone(&prev.foreign),
                    plan_heads: prev.plan_heads.clone(),
                    retirement_origins: Arc::clone(&prev.retirement_origins),
                    coord: OnceLock::new(),
                    tensions: Arc::default(),
                    dismissals: Arc::clone(&prev.dismissals),
                    mention_dismissals: Arc::clone(&prev.mention_dismissals),
                    semantic: Arc::clone(&prev.semantic),
                    lease_ttl_ms: prev.lease_ttl_ms,
                    coverage_memo: Default::default(),
                    memo: Default::default(),
                    history: Arc::new(crate::partial_history::HistoryCell::capture(
                        &self.store.reader(),
                    )),
                    detectors: self.detectors,
                    error: Some(e.clone()),
                }));
                sealed?;
                Err(e)
            }
        }
    }

    /// Publishes the open batch of an import (plan M4bc; modelled on `publish_removal`). Before
    /// the seal, the next state is built (the foreign state read included) and the batch's
    /// moves are computed against it; a failure or a panic of either abandons the whole batch
    /// (`Rdy::abandon_import`) and publishes nothing: there is no fallback that seals without
    /// the state or the moves. A seal refused before any append abandons the batch too; a
    /// failed seal whose rollback is confirmed returns its own error; one whose rollback the
    /// store cannot prove returns the indeterminate refusal. On a seal, the state is published
    /// and the batch's events emitted as `publish` does. Ordinary writes keep `publish`.
    pub(crate) fn publish_import(&mut self, delta: Delta) -> Result<(), RdyError> {
        let recheck = self.recheck.take();
        self.commit_seed = None;
        let prev = self.state.load_full();
        // a state that holds an error has nothing to carry over
        let delta = if prev.error.is_some() {
            Delta::Full
        } else {
            delta
        };
        let built = crate::import_prepared::fault(crate::import_prepared::ImportFault::StateBuild)
            .and_then(|()| self.next_state(&prev, delta, None));
        let mut next = match built {
            Ok(next) => next,
            Err(e) => return Err(self.abandon_import(e)),
        };
        let rec = match self.import_moves(&prev, &next, recheck) {
            Ok(rec) => rec,
            Err(e) => return Err(self.abandon_import(e)),
        };
        let last = match &rec {
            Some(r) if !r.is_empty() => {
                debug_assert_eq!(r.invalid(), None, "{r:?}");
                vec![r.frame()]
            }
            _ => vec![],
        };
        if let Err(f) = self.store.seal_reporting(last) {
            return Err(match f.rollback {
                None => self.abandon_import(f.error.into()),
                Some(rdy_store::Rollback::Unproven) => {
                    crate::import_prepared::import_indeterminate()
                }
                Some(_) => f.error.into(),
            });
        }
        (next.seq, next.features) = read_state::log_end_features(&self.store);
        let next = Arc::new(next);
        if rec.is_some() {
            // the sealed moves fold the log to this state
            self.logged = Some(Arc::clone(&next));
            self.transition_error = None;
            self.stamp_baseline();
        }
        self.state.store(next);
        self.emit_last_batch();
        Ok(())
    }

    /// The moves of the open import batch, computed against `next` by the closed rule of
    /// `seal_with_moves` (`None` when the batch computes none). Any error, or a panic, is
    /// returned: the caller abandons the batch.
    fn import_moves(
        &self,
        prev: &ReadState,
        next: &ReadState,
        recheck: Option<Cause>,
    ) -> Result<Option<TransitionsV1>, RdyError> {
        let frames: Vec<(u8, Hash)> = self.store.open_batch().unwrap_or_default().to_vec();
        let Some(cause) = self.batch_cause(&frames, recheck) else {
            return Ok(None);
        };
        self.compute_moves(prev, next, &frames, cause, None)
            .map(Some)
    }

    /// The step the first batch after open carries its tension set across, by `delta` (and
    /// `forward`, a fast forward of canon's ops); `None` when it carries none, and the batch
    /// takes the full reconcile. [`Rdy::step_holds`] checks the next state agrees.
    fn first_step(
        &self,
        delta: &Delta,
        forward: Option<&(Hash, Vec<Op>)>,
    ) -> Option<(CarryStep, StepGate)> {
        Some(match delta {
            Delta::Seq | Delta::Tags => (CarryStep::Same, StepGate::Foreign),
            Delta::Coord { closed } if closed.is_empty() => (CarryStep::Same, StepGate::Alt),
            Delta::View { .. } | Delta::Coord { .. } => (CarryStep::Views, StepGate::Alt),
            Delta::Commit { view, change, ops } if self.carries_tensions(ops) => (
                CarryStep::Commit {
                    change: *change,
                    view: view.clone(),
                    ops: ops.clone(),
                },
                StepGate::Foreign,
            ),
            Delta::Landed { ops, .. } => (CarryStep::Landed(ops.clone()), StepGate::Alt),
            Delta::Full => {
                let (from, ops) = forward?;
                (CarryStep::Landed(ops.clone()), StepGate::Forward(*from))
            }
            _ => return None,
        })
    }

    /// `step`'s carry when `next` (built from `prev`) reads what the carry takes as unchanged:
    /// the same foreign state, and for a view op or a landing the same alternative sets' members;
    /// for a fast forward, what [`Rdy::forward_holds`] checks.
    fn step_holds(
        &self,
        prev: &ReadState,
        next: &ReadState,
        (step, gate): (CarryStep, StepGate),
    ) -> Option<CarryStep> {
        let holds = match gate {
            StepGate::Foreign => Arc::ptr_eq(&prev.foreign, &next.foreign),
            StepGate::Alt => {
                Arc::ptr_eq(&prev.foreign, &next.foreign)
                    && next.coord_heads.alt_members == prev.coord_heads.alt_members
            }
            StepGate::Forward(from) => matches!(self.forward_holds(prev, next, from), Ok(true)),
        };
        holds.then_some(step)
    }

    /// Seals the open batch (or writes a batch of its own) with the moves between the logged
    /// state and `next`, by the closed rule: a batch with a frame that can move something logs
    /// under its own cause; else `recheck` names the cause (a `recheck` before anything was
    /// logged computes nothing); else nothing is computed. With nothing logged since open, the
    /// baseline is the store's open-move tables (`reconcile_moves`). A failure or a panic of
    /// the computation never fails the write: the batch is sealed with no record, `logged`
    /// stays, and `transition_error` holds the error. Returns the number of moves logged, or
    /// `None` when none were computed. A failed seal is returned.
    fn seal_with_moves(
        &mut self,
        prev: &ReadState,
        next: &ReadState,
        recheck: Option<Cause>,
        step: Option<&CarryStep>,
    ) -> Result<Option<usize>, RdyError> {
        // a read-only store (D-WWAK7) logs no moves: its reads build the same state in memory,
        // and no write leaves a batch open
        if self.store.access() == rdy_store::format::StoreAccess::ReadOnly {
            return Ok(None);
        }
        let frames: Vec<(u8, Hash)> = self.store.open_batch().unwrap_or_default().to_vec();
        let Some(cause) = self.batch_cause(&frames, recheck) else {
            self.store.seal(vec![])?;
            return Ok(None);
        };
        let rec = match self.compute_moves(prev, next, &frames, cause, step) {
            Ok(rec) => rec,
            Err(e) => return self.seal_without_moves(e),
        };
        if rec.is_empty() {
            self.store.seal(vec![])?;
        } else {
            debug_assert_eq!(rec.invalid(), None, "{rec:?}");
            self.store.seal(vec![rec.frame()])?;
        }
        self.transition_error = None;
        Ok(Some(transitions::count(&rec)))
    }

    /// Which moves a batch of `frames` logs, by the closed rule of `seal_with_moves`: `None`,
    /// nothing to compute; `Some(None)`, the batch's own cause; `Some(Some(c))`, cause `c`. A
    /// holder's batches never compute moves: it has no canon, views or open-move tables.
    fn batch_cause(&self, frames: &[(u8, Hash)], recheck: Option<Cause>) -> Option<Option<Cause>> {
        let cause = if !frames.is_empty() && transitions::can_move(&self.store.reader(), frames) {
            Some(None)
        } else {
            match recheck {
                Some(Cause::Recheck) if self.logged.is_none() => None,
                Some(c) => Some(Some(c)),
                None => None,
            }
        };
        cause.filter(|_| !self.is_holder())
    }

    /// The moves between the logged state (or, with nothing logged since open, the store's
    /// open-move tables) and `next`, for a batch of `frames` under `cause`. A panic of the
    /// computation is an `E_INTERNAL` error.
    fn compute_moves(
        &self,
        prev: &ReadState,
        next: &ReadState,
        frames: &[(u8, Hash)],
        cause: Option<Cause>,
        step: Option<&CarryStep>,
    ) -> Result<TransitionsV1, RdyError> {
        let logged = self.logged.as_deref();
        let computed = catch_unwind(AssertUnwindSafe(|| match logged {
            Some(base) => transitions::moves(base, next, frames, cause),
            // the batch's own moves take `cause`; the moves since open, `reopened`. With the
            // baseline record (D-77GYQ), around `step`
            None => self.first_batch_moves(prev, next, frames, cause, step),
        }));
        match computed {
            Ok(r) => r,
            Err(p) => {
                let text = match p.downcast_ref::<&str>() {
                    Some(s) => (*s).to_string(),
                    None => p
                        .downcast_ref::<String>()
                        .cloned()
                        .unwrap_or_else(|| "a panic with no message".to_string()),
                };
                Err(RdyError::new(
                    crate::E_INTERNAL,
                    format!("internal error: {text}"),
                    "report this as a bug in rdy",
                ))
            }
        }
    }

    /// Seals the open batch with no record after the moves could not be computed (`e`).
    fn seal_without_moves(&mut self, e: RdyError) -> Result<Option<usize>, RdyError> {
        self.store.seal(vec![])?;
        self.transition_error = Some(e);
        Ok(None)
    }

    /// Seals the open batch, if one is open, with its moves (`publish(Delta::Seq)`); else does
    /// nothing. A raw write through `store_mut()` stays in the open batch until this or the next
    /// publish.
    pub fn seal_open(&mut self) -> Result<(), RdyError> {
        if self.store.open_batch().is_some() {
            self.publish(Delta::Seq)
        } else {
            Ok(())
        }
    }

    /// Logs the moves between the store's open-move tables and the current state, as one batch
    /// of cause `reopened`: what changed while no rdy ran (the pack, or the rdy build). Returns
    /// the number of moves logged: 0 when the log already folds to the current sets, or when a
    /// write since open already reconciled. The daemon calls it once after `ready`.
    pub fn reconcile_transitions(&mut self) -> Result<usize, RdyError> {
        if self.logged.is_some() {
            return Ok(0);
        }
        self.recheck = Some(Cause::Reopened);
        self.publish_logging(Delta::Seq)
    }

    /// The error of the last batch whose moves could not be computed; cleared by the next
    /// batch that computes them.
    pub fn last_transition_error(&self) -> Option<&RdyError> {
        self.transition_error.as_ref()
    }

    fn emit_last_batch(&mut self) {
        let end = self.store.last_batch_end();
        if end > self.last_emitted {
            match events::events_for_batch(&self.store.reader(), end, self.store.last_batch()) {
                Ok(events) => {
                    for e in events {
                        self.events.publish(Arc::new(e));
                    }
                }
                Err(e) => self.emit_error = Some(e),
            }
            self.last_emitted = end;
        }
    }

    /// A receiver of every event emitted from now on (evt1). Events committed before the
    /// subscription are not sent; `replay_events` covers them.
    pub fn subscribe(&self) -> std::sync::mpsc::Receiver<Arc<Event>> {
        self.events.subscribe()
    }

    /// The events of every committed batch in the log from `from` to its end, in log order: what
    /// a subscriber would have received had it been listening since `from`. The first batch
    /// whose events cannot be read ends the walk with its error.
    pub fn replay_events(&self, from: Location) -> Result<Vec<Event>, RdyError> {
        events::replay(&self.store.reader(), from, self.store.log_end())
    }

    /// The error of the latest batch since open whose events could not be read and so were never
    /// emitted live; later batches that emit do not clear it. A replay over that batch returns
    /// the same error.
    pub fn last_emit_error(&self) -> Option<&RdyError> {
        self.emit_error.as_ref()
    }

    /// Test hook: the end of the last batch whose events were emitted.
    #[doc(hidden)]
    pub fn last_emitted_seq(&self) -> Location {
        self.last_emitted
    }

    /// The state after `delta`; `seed`, what a write built for its receipt
    /// ([`read_state::CommitSeed`]), seeds a commit's view when it was built on the same build.
    fn next_state(
        &self,
        prev: &ReadState,
        delta: Delta,
        seed: Option<&read_state::CommitSeed>,
    ) -> Result<ReadState, RdyError> {
        // a full publish (open, invalidate, reindex, a pack reload) reads everything again
        if matches!(delta, Delta::Full) {
            return self.full_state(
                prev,
                self.store.reader(),
                &prev.coord_heads,
                self.epoch_caches(),
            );
        }
        let (seq, features) = read_state::log_end_features(&self.store);
        let canon_head = self.store.canon_head()?;
        // D-Z0EMP: a publish that moves nothing a landing detection reads may keep the landings
        // the state before detected (checked once the next state is built)
        let may_keep_landing = matches!(delta, Delta::Seq)
            && crate::tensions::set::landing_reuse()
            && self.batch_keeps_landing();
        // every publish but a full one carries the name, description and review rules from the
        // previous state
        let (
            name,
            description,
            require_up_to_date,
            idle_days,
            coverage_target,
            coverage_gate,
            (propose_cadence, propose_changes),
            decisions_home,
            site_base_path,
            lease_ttl_ms,
        ) = (
            Arc::clone(&prev.name),
            prev.description.clone(),
            prev.require_up_to_date,
            prev.idle_days,
            prev.coverage_target,
            prev.coverage_gate,
            (prev.propose_cadence, prev.propose_changes),
            prev.decisions_home.clone(),
            prev.site_base_path.clone(),
            prev.lease_ttl_ms,
        );
        // the coordination refs: re-read by a publish that may have moved them, else carried. A
        // landing moves them only when it closed members of a set or chose an alternative (its
        // record says so; altg1)
        let coord_moved = match &delta {
            Delta::Coord { .. } => true,
            Delta::Landed {
                landing, closed, ..
            } => !closed.is_empty() || self.store.landing(landing)?.chosen.is_some(),
            _ => false,
        };
        let coord_heads = if coord_moved {
            Arc::new(self.coord_heads(&prev.coord_heads)?)
        } else {
            Arc::clone(&prev.coord_heads)
        };
        // the foreign state: re-read for the sources whose newest entry moved, else carried
        let foreign = if self.has_foreign_feature() {
            crate::foreign::ForeignState::after(&prev.foreign, &self.store.reader(), seq)?
        } else {
            Arc::clone(&prev.foreign)
        };
        // the plan refs: only the plan writers move them, each beside its PLAN frame, so a
        // publish whose batch holds no PLAN carries them, and one that does re-reads only the
        // refs of the views its PLAN frames name (final review F3)
        let batch = match self.store.open_batch() {
            Some(frames) => frames,
            None => self.store.last_batch(),
        };
        let plans: Vec<Hash> = batch
            .iter()
            .filter(|(k, _)| *k == rdy_store::kinds::PLAN)
            .map(|(_, h)| *h)
            .collect();
        let plan_heads = if plans.is_empty() {
            prev.plan_heads.clone()
        } else {
            crate::plan::api::plan_heads_after(&self.store.reader(), &prev.plan_heads, &plans)?
        };
        // the tension set reads canon, the in-flight changes and the open alternative sets
        // (edit collision skips members of one set): a publish that moves none keeps it
        let tensions = match &delta {
            // a delivery or a revocation moves the foreign state, which the tensions across
            // projects read (repo links, D-Y49PX): the next read builds the set in full; canon's
            // memo holds no such tension, so it stays
            _ if !Arc::ptr_eq(&foreign, &prev.foreign) => Arc::default(),
            Delta::Seq | Delta::Tags | Delta::Dismissed { .. } | Delta::MentionReviewed { .. } => {
                Arc::clone(&prev.tensions)
            }
            Delta::Coord { closed }
                if closed.is_empty() && coord_heads.alt_members == prev.coord_heads.alt_members =>
            {
                Arc::clone(&prev.tensions)
            }
            // plan M2e2: a view op (or a close of alternative members that keeps the sets'
            // members) moves only which changes are in flight and in which views; a built set
            // (or one the state before can carry to) is carried, re-detected around the changes
            // that moved, so the batch's moves follow its delta
            Delta::View { .. } | Delta::Coord { .. }
                if coord_heads.alt_members == prev.coord_heads.alt_members =>
            {
                match prev.tensions_without_build() {
                    Some(set) => Arc::new(TensionCell::after_views(set)),
                    None => Arc::default(),
                }
            }
            // tcar1: a commit carries a built set, re-detecting around the blocks it writes. A
            // set the state before has not read yet but can carry is carried now (its cost
            // follows that commit), so a run of commits that nobody reads in between keeps
            // carrying instead of leaving the next read a full build
            Delta::Commit { view, change, ops } if self.carries_tensions(ops) => {
                match prev.tensions_without_build() {
                    Some(set) if self.writes_fresh(prev, &set, ops) => {
                        Arc::new(TensionCell::carrying(set, *change, view.clone()))
                    }
                    _ => Arc::default(),
                }
            }
            // plan M2e2: a landing moves canon by its ops and takes its changes out of flight;
            // a built set (or one the state before can carry to) is carried, re-detected around
            // the blocks the ops write and the changes that moved, with the new canon's part
            Delta::Landed { ops, .. }
                if coord_heads.alt_members == prev.coord_heads.alt_members =>
            {
                match prev.tensions_without_build() {
                    Some(set) => Arc::new(TensionCell::after_landing(set, ops.clone())),
                    None => Arc::default(),
                }
            }
            // a verdict or an acceptance: a built set (or one the state before can carry to)
            // is carried, its stored kinds re-detected around the pairs' blocks; else the next
            // read builds in full
            Delta::Verdict { blocks, .. } => match prev.tensions_without_build() {
                Some(set) => Arc::new(TensionCell::after_verdict(set, blocks.clone())),
                None => Arc::default(),
            },
            _ => Arc::default(),
        };
        // the verdicts and semantic tensions: re-read by a full publish, the written pairs re-read
        // by a verdict, else carried
        let semantic = match &delta {
            Delta::Verdict { keys, .. } => {
                Arc::new(prev.semantic.reread(&self.store.reader(), keys)?)
            }
            _ => Arc::clone(&prev.semantic),
        };
        // the dismissals: re-read by a full publish, one added by a dismissal, else carried
        let dismissals = match &delta {
            Delta::Dismissed { reviews } => {
                let mut map = (*prev.dismissals).clone();
                for (vkey, review) in reviews {
                    map.insert(*vkey, *review);
                }
                Arc::new(map)
            }
            _ => Arc::clone(&prev.dismissals),
        };
        // the dismissed mentions: re-read by a full publish (only the pairs whose latest review
        // dismisses), one changed by a mention review, else carried
        let mention_dismissals = match &delta {
            Delta::MentionReviewed {
                block,
                entity,
                review,
                dismissed,
            } => {
                let key = (block.clone(), entity.clone());
                Arc::new(if *dismissed {
                    prev.mention_dismissals.update(key, *review)
                } else {
                    prev.mention_dismissals.without(&key)
                })
            }
            _ => Arc::clone(&prev.mention_dismissals),
        };
        let (canon, views, tags, inflight_cell) = match delta {
            Delta::Full => unreachable!("a full publish is built by full_state"),
            Delta::Commit { view, change, ops } => {
                let mut views = prev.views.clone();
                match self.view_entry(&view)? {
                    Some(mut next) => {
                        // the build the write applied to: the view's own on the same base; or
                        // canon's, for a view that read canon (no ref yet, or empty) and now
                        // sits on canon's head (the float catch-up may have moved its base).
                        // A build on an old base never seeds the write after a catch-up.
                        let pred = match prev.views.get(&view) {
                            Some(e) if e.base == next.base && e.built_ok().is_some() => {
                                e.built_ok()
                            }
                            Some(e) if e.included.is_empty() && next.base == prev.canon_head => {
                                prev.canon.built_ok()
                            }
                            None if next.base == prev.canon_head => prev.canon.built_ok(),
                            _ => None,
                        };
                        // carrying the build assumes the ops merge clean; a create of an id that was
                        // ever deleted merges against the delete that removed it, so that view
                        // is built again instead
                        let recreates = ops.iter().filter_map(|op| match op {
                            Op::Create { block } => Some(&block.id),
                            _ => None,
                        });
                        if let Some(b) = pred.filter(|b| b.conflicts.is_empty())
                            && !self.store.ever_deleted(recreates)?
                        {
                            next.seed(b.after_seeded(&ops, self.pack(), seed));
                        }
                        views.insert(view.clone(), Arc::new(next));
                    }
                    None => {
                        views.remove(&view);
                    }
                }
                let inflight =
                    self.inflight_after_commit(prev, &views, &view, change, &ops, canon_head);
                (
                    Arc::clone(&prev.canon),
                    views,
                    Arc::clone(&prev.tags),
                    inflight,
                )
            }
            Delta::Landed {
                landing,
                view,
                ops,
                rebased,
                closed,
            } => {
                let mut canon = Entry::new(None, Some(landing), None, Arc::new(vec![]));
                if let Some(b) = prev.canon.built_ok() {
                    canon.seed(b.after(&ops, self.pack()));
                }
                // the proposing view and every view the landing rebased (it is one of them) start
                // unbuilt, on the landing: a stale entry would seed the next commit into it from
                // the old base
                let mut views = prev.views.clone();
                let mut names = rebased;
                if !names.contains(&view) {
                    names.push(view);
                }
                for name in names {
                    match self.view_entry(&name)? {
                        Some(next) => {
                            views.insert(name, Arc::new(next));
                        }
                        None => {
                            views.remove(&name);
                        }
                    }
                }
                // the members the landing closed (not rebased): their heads re-read, their
                // builds dropped
                for name in closed {
                    self.reread_view(prev, &mut views, name)?;
                }
                (
                    Arc::new(canon),
                    views,
                    Arc::clone(&prev.tags),
                    Arc::default(),
                )
            }
            Delta::View { view } => {
                let mut views = prev.views.clone();
                self.reread_view(prev, &mut views, view)?;
                let inflight = self.inflight_after_views(prev, &views, canon_head)?;
                (
                    Arc::clone(&prev.canon),
                    views,
                    Arc::clone(&prev.tags),
                    inflight,
                )
            }
            Delta::Coord { closed } => {
                let mut views = prev.views.clone();
                for view in closed {
                    self.reread_view(prev, &mut views, view)?;
                }
                let inflight = self.inflight_after_views(prev, &views, canon_head)?;
                (
                    Arc::clone(&prev.canon),
                    views,
                    Arc::clone(&prev.tags),
                    inflight,
                )
            }
            Delta::Tags => (
                Arc::clone(&prev.canon),
                prev.views.clone(),
                Arc::new(self.version_tags()?),
                Arc::clone(&prev.inflight_cell),
            ),
            Delta::Seq
            | Delta::Dismissed { .. }
            | Delta::MentionReviewed { .. }
            | Delta::Verdict { .. } => (
                Arc::clone(&prev.canon),
                prev.views.clone(),
                Arc::clone(&prev.tags),
                Arc::clone(&prev.inflight_cell),
            ),
        };
        // fix round 2 (FW-PF2): a first coverage read may carry the coverage the state before
        // memoised (the carry checks what it read); a full publish starts over. r7002: only for
        // canon, the in-flight scope and the views that are open with a change in the next
        // state
        let coverage_memo = crate::coverage::CoverageMemo::after(&prev.coverage_memo, |label| {
            crate::coverage::carries_label(&views, label)
        });
        let mut next = ReadState {
            seq,
            features,
            check_records: crate::read_state::check_records(&self.store),
            canon_head,
            canon,
            views,
            tags,
            pack: Arc::clone(&self.pack),
            areas: Arc::clone(&self.areas),
            rules: StateRules::Loaded(Arc::clone(&self.rules)),
            root: Arc::clone(&prev.root),
            reads_files: prev.reads_files,
            explicit_base: prev.explicit_base,
            name,
            description,
            require_up_to_date,
            idle_days,
            coverage_target,
            coverage_gate,
            propose_cadence,
            propose_changes,
            decisions_home,
            site_base_path,
            reader: self.store.reader(),
            as_of: Arc::clone(&self.as_of),
            vpos: Arc::clone(&self.vpos),
            proposal_touched: Arc::clone(&self.proposal_touched),
            canon_step_cache: Arc::clone(&self.canon_step_cache),
            inflight_cell,
            coord_heads,
            foreign,
            plan_heads,
            retirement_origins: Arc::clone(&prev.retirement_origins),
            coord: OnceLock::new(),
            tensions,
            dismissals,
            mention_dismissals,
            semantic,
            lease_ttl_ms,
            coverage_memo,
            memo: Default::default(),
            history: Arc::new(crate::partial_history::HistoryCell::capture(
                &self.store.reader(),
            )),
            detectors: self.detectors,
            error: None,
        };
        if may_keep_landing && LandingInputs::of(prev).same(&LandingInputs::of(&next)) {
            next.memo = ReadMemo::keeping_landing(&prev.memo);
        }
        Ok(next)
    }

    /// Whether the open batch holds only frames no landing detection reads: a proposal's
    /// version, its plan, its assessment and its answers, with their refs (`proposal/`,
    /// `open/`, `plan/`, `answer/`, `pending/`), and the manifest a feature's first use records.
    /// The proposal's own records move the store's sequence, never what its landing reads.
    /// With no open batch, what was written since the state before is not known; a ref update
    /// that cannot be read is not known either. Neither keeps anything.
    fn batch_keeps_landing(&self) -> bool {
        let Some(frames) = self.store.open_batch() else {
            return false;
        };
        let reader = self.store.reader();
        frames.iter().all(|(kind, h)| match *kind {
            kinds::PROPOSAL | kinds::PLAN | kinds::ASSESSMENT | kinds::ANSWER => true,
            kinds::REF_UPDATE => reader
                .get_typed::<kinds::RefUpdate>(kinds::REF_UPDATE, h)
                .is_ok_and(|r| {
                    LANDING_UNREAD_REFS.iter().any(|p| r.name.starts_with(p))
                        || r.name == rdy_store::format::REF_STORE_FEATURES
                }),
            _ => false,
        })
    }

    /// Whether a commit of `ops` may carry the tension set: no op is a delete, no update writes
    /// a structural block (a rename or retitle moves every descendant's path, and so its
    /// areas), and no update moves a block or changes its `lifecycle` against its base (which
    /// every descendant's effective lifecycle reads). A created structural block (a new doc,
    /// section or folder) carries: it has no descendant but the blocks the same change
    /// creates, which are seeds, so it moves no other block's path, areas or lifecycle, when
    /// its id is new (`writes_fresh`, checked once the set before is in hand). An unreadable
    /// base never carries.
    fn carries_tensions(&self, ops: &[rdy_model::Op]) -> bool {
        crate::tensions::set::ops_carry(&self.pack, &self.store.reader(), ops)
    }

    /// Whether `ops` leave every other block's reads as the seeds' re-detection sees them, by
    /// what the in-flight state before holds (`set` is its tension set): no block they write
    /// has an in-flight delete, and every block they create is new (no change ever deleted it,
    /// canon does not hold it, no in-flight change writes it). A write on a block another
    /// change deletes, or the re-create of a deleted id, gives back to blocks no seed covers
    /// what the delete took (an `affects` target's path gives its deciders their areas); a
    /// create of an id another view created is a create/create conflict the in-flight merge
    /// drops, so the blocks written under that id elsewhere lose their path. None of them
    /// carries. A failed index read never carries.
    pub(crate) fn writes_fresh(
        &self,
        prev: &ReadState,
        set: &crate::tensions::set::TensionSet,
        ops: &[rdy_model::Op],
    ) -> bool {
        use rdy_model::Op;
        let deleted_in_flight =
            |b: &rdy_model::BlockId| set.writes().all_on(b).iter().any(|w| w.new.is_none());
        if ops.iter().any(|op| deleted_in_flight(op.block_id())) {
            return false;
        }
        let created: Vec<&rdy_model::BlockId> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Create { block } => Some(&block.id),
                _ => None,
            })
            .collect();
        if created.is_empty() {
            return true;
        }
        let Ok(canon) = prev.materialized(&crate::Scope::Canon) else {
            return false;
        };
        created
            .iter()
            .all(|b| canon.get(b).is_none() && set.writes().all_on(b).is_empty())
            && !self
                .store
                .ever_deleted(created.iter().copied())
                .unwrap_or(true)
    }

    /// Re-reads view `view`'s entry into `views` (`Delta::View`, and each view `Delta::Coord`
    /// closed). View ops that left the base and the set as they were (an own) keep the build;
    /// a close drops it, so a closed view holds no copy until it is read again; any other change
    /// starts unbuilt.
    fn reread_view(
        &self,
        prev: &ReadState,
        views: &mut imbl::HashMap<String, Arc<Entry>>,
        view: String,
    ) -> Result<(), RdyError> {
        match self.view_entry(&view)? {
            Some(mut next) => {
                if let Some(e) = prev.views.get(&view)
                    && !next.head.as_ref().is_some_and(|h| h.closed)
                    && e.base == next.base
                    && e.included == next.included
                    && let Some(b) = e.built_ok()
                {
                    next.seed_shared(Arc::clone(b));
                }
                views.insert(view, Arc::new(next));
            }
            None => {
                views.remove(&view);
            }
        }
        Ok(())
    }

    /// The coordination refs as the store holds them now, with the open-set index carried from
    /// `prev` for every set that did not move (`CoordHeads::read`).
    fn coord_heads(&self, prev: &CoordHeads) -> Result<CoordHeads, RdyError> {
        let reader = self.store.reader();
        CoordHeads::read(
            &reader,
            prev,
            reader.intent_heads()?.into_iter().collect(),
            reader.alt_heads()?.into_iter().collect(),
        )
    }

    /// insc1: the in-flight cell after `change` (with `ops`) was committed to `view`. When the
    /// previous set was computed and `view` is open, the set is the previous one plus `change`
    /// (held by `view` alone). The previous build is carried, with `ops` applied, when it is
    /// computed, no op writes a block its merge holds a conflict on, every op applies cleanly to
    /// its materialization, no op creates an id that was ever deleted, and the change depends on
    /// the last writer (in the merge's order) of every block it writes: a new change is depended
    /// on by none, so it then merges after every writer of its blocks and a rebuild equals the
    /// carry. The merge settles each block on its own, so a conflict on a block the change does
    /// not write stays as it was (perf3: one open conflict made every commit merge the whole
    /// in-flight set again). Anything else starts unbuilt.
    fn inflight_after_commit(
        &self,
        prev: &ReadState,
        views: &imbl::HashMap<String, Arc<Entry>>,
        view: &str,
        change: rdy_model::Hash,
        ops: &[rdy_model::Op],
        canon_head: Option<rdy_model::Hash>,
    ) -> Arc<InflightCell> {
        let Some(before) = prev.inflight_cell.set_ok() else {
            return Arc::default();
        };
        let open = views
            .get(view)
            .and_then(|e| e.head.as_ref())
            .is_some_and(|h| !h.closed);
        if !open || prev.canon_head != canon_head || before.views_of.contains_key(&change) {
            return Arc::default();
        }
        let mut set = before.as_ref().clone();
        let at = set.changes.partition_point(|c| *c < change);
        set.changes.insert(at, change);
        set.views_of.insert(change, vec![view.to_string()]);
        let cell = InflightCell::with_set(Arc::new(set));
        let carry = match (prev.inflight_cell.built_ok(), prev.inflight_cell.last.get()) {
            // a create of an id that was ever deleted merges against the delete that removed
            // it, not cleanly: such a commit (or a failed index read) rebuilds the set
            (Some(b), Some(last))
                if !writes_a_conflict(&b.conflicts, ops)
                    && read_state::applies_cleanly(&b.m, ops)
                    && !self
                        .store
                        .ever_deleted(ops.iter().filter_map(|op| match op {
                            Op::Create { block } => Some(&block.id),
                            _ => None,
                        }))
                        .unwrap_or(true) =>
            {
                self.merges_last(change, ops, last).then_some((b, last))
            }
            _ => None,
        };
        if let Some((b, last)) = carry {
            let set = cell.set_ok().expect("set above");
            let mut entry = read_state::inflight_entry(canon_head, set);
            entry.seed(b.after(ops, self.pack()));
            let _ = cell.entry.set(Ok(Arc::new(entry)));
            let mut last = last.as_ref().clone();
            for op in ops {
                last.insert(op.block_id().clone(), change);
            }
            let _ = cell.last.set(Arc::new(last));
        }
        Arc::new(cell)
    }

    /// Whether `change` depends on the last in-flight writer of every block `ops` write; an
    /// unreadable change never carries.
    fn merges_last(
        &self,
        change: rdy_model::Hash,
        ops: &[rdy_model::Op],
        last: &read_state::LastWriters,
    ) -> bool {
        let writers: Vec<&rdy_model::Hash> = ops
            .iter()
            .filter_map(|op| last.get(op.block_id()))
            .collect();
        if writers.is_empty() {
            return true;
        }
        let Ok(c) = self.store.reader().change(&change) else {
            return false;
        };
        writers.iter().all(|w| c.deps.contains(w))
    }

    /// insc1: the in-flight cell after view ops (`Delta::View`, `Delta::Coord`). When the
    /// previous set was computed, the set is recomputed from `views`: an equal set keeps the
    /// previous cell, the same changes held by other views keep its build, anything else starts
    /// unbuilt. A previous set never computed leaves the new cell to compute on first read.
    fn inflight_after_views(
        &self,
        prev: &ReadState,
        views: &imbl::HashMap<String, Arc<Entry>>,
        canon_head: Option<rdy_model::Hash>,
    ) -> Result<Arc<InflightCell>, RdyError> {
        let Some(before) = prev.inflight_cell.set_ok() else {
            return Ok(Arc::default());
        };
        let set = read_state::inflight_set_of(&self.store.reader(), views)?;
        let same_base = prev.canon_head == canon_head;
        let entry_ok = !matches!(prev.inflight_cell.entry.get(), Some(Err(_)));
        if same_base && entry_ok && **before == set {
            return Ok(Arc::clone(&prev.inflight_cell));
        }
        let same_changes = same_base && before.changes == set.changes;
        let cell = InflightCell::with_set(Arc::new(set));
        if same_changes && let Some(Ok(entry)) = prev.inflight_cell.entry.get() {
            let _ = cell.entry.set(Ok(Arc::clone(entry)));
            // the shared entry may finish building through the previous state, which then
            // records `last` there only: this cell then lacks it and never carries the build
            if let Some(last) = prev.inflight_cell.last.get() {
                let _ = cell.last.set(Arc::clone(last));
            }
        }
        Ok(Arc::new(cell))
    }

    /// An unbuilt entry for view `name` as the store holds it now (head and set read together);
    /// None if the view has no ref.
    fn view_entry(&self, name: &str) -> Result<Option<Entry>, RdyError> {
        view_entry_in(&self.store, name)
    }

    /// The full builder behind every `Delta::Full` publish: a state read entirely from `reader`
    /// (canon's head, every view's head and set, the tags, the coordination refs, the verdicts
    /// and semantic tensions, the dismissals), with every cell empty, the shared caches `caches`,
    /// and the open-set index carried from `coord_from` for every set that did not move. The
    /// name, description and review rules come from the config loaded at open or by the last
    /// successful reload, never from the files again: a broken file must not turn the review
    /// gate off (#832).
    ///
    /// An ordinary full publish reads through the store's reader with the writer's caches and
    /// `prev`'s coordination heads; a removal's private preview and the state after a removal
    /// pass a reader of their own, new caches and no coordination heads, so nothing built from
    /// another epoch is shared (plan Redaction, Task 10).
    fn full_state(
        &self,
        prev: &ReadState,
        reader: StoreReader,
        coord_from: &CoordHeads,
        caches: EpochCaches,
    ) -> Result<ReadState, RdyError> {
        let (seq, features) = read_state::log_end_features(&self.store);
        let canon_head = reader.canon_head()?;
        let cfg = &self.config;
        let (name, description) = site_identity(&prev.root, cfg);
        let coord_heads = Arc::new(CoordHeads::read(
            &reader,
            coord_from,
            reader.intent_heads()?.into_iter().collect(),
            reader.alt_heads()?.into_iter().collect(),
        )?);
        let foreign = Arc::new(if self.has_foreign_feature() {
            crate::foreign::ForeignState::read(&reader, seq, None)?
        } else {
            crate::foreign::ForeignState::empty(seq)
        });
        let plan_heads = crate::plan::api::plan_heads_in(&reader)?;
        let semantic = Arc::new(SemanticState::read(&reader)?);
        let dismissals = Arc::new(reader.dismissals()?.into_iter().collect());
        // only the pairs whose latest review dismisses
        let mut mention_dismissals = imbl::OrdMap::new();
        for (block, entity, review) in reader.mention_reviews()? {
            if reader.review(&review)?.verdict == Verdict::Dismiss {
                mention_dismissals.insert((block, entity), review);
            }
        }
        let mut views = imbl::HashMap::new();
        for (name, _) in reader.refs_with_prefix("view/")? {
            let name = name.strip_prefix("view/").unwrap_or(&name).to_string();
            if let Some(e) = view_entry_in(&reader, &name)? {
                views.insert(name, Arc::new(e));
            }
        }
        let canon = Entry::new(None, canon_head, None, Arc::new(vec![]));
        let tags = tags_in(&reader)?;
        Ok(ReadState {
            seq,
            features,
            check_records: crate::read_state::check_records(&self.store),
            canon_head,
            canon: Arc::new(canon),
            views,
            tags: Arc::new(tags),
            pack: Arc::clone(&self.pack),
            areas: Arc::clone(&self.areas),
            rules: StateRules::Loaded(Arc::clone(&self.rules)),
            root: Arc::clone(&prev.root),
            reads_files: prev.reads_files,
            explicit_base: prev.explicit_base,
            name,
            description,
            require_up_to_date: cfg.require_up_to_date(),
            idle_days: cfg.idle_days(),
            coverage_target: cfg.coverage_target(),
            coverage_gate: cfg.coverage_gate(),
            propose_cadence: cfg.propose_cadence(),
            propose_changes: cfg.propose_changes(),
            decisions_home: cfg.decisions_home(),
            site_base_path: cfg.site.base_path.clone(),
            history: Arc::new(crate::partial_history::HistoryCell::capture(&reader)),
            reader,
            as_of: caches.as_of,
            vpos: caches.vpos,
            proposal_touched: caches.proposal_touched,
            canon_step_cache: caches.canon_step_cache,
            inflight_cell: Arc::default(),
            coord_heads,
            foreign,
            plan_heads,
            retirement_origins: Arc::default(),
            coord: OnceLock::new(),
            tensions: Arc::default(),
            dismissals,
            mention_dismissals: Arc::new(mention_dismissals),
            semantic,
            lease_ttl_ms: i64::from(cfg.lease_ttl_minutes()) * 60_000,
            coverage_memo: crate::coverage::CoverageMemo::default(),
            memo: Default::default(),
            detectors: self.detectors,
            error: None,
        })
    }

    /// A private state of the store as it stands, over a full-check reader
    /// (`StoreReader::full_history_reader`): every canon walk and check takes the whole history
    /// with no partial-history exception, while the incomplete history ref is kept. The full
    /// check reads it; it is never published.
    pub(crate) fn full_history_state(&self) -> Result<ReadState, RdyError> {
        let reader = self.store.reader().full_history_reader();
        let prev = self.state.load_full();
        self.full_state(&prev, reader, &CoordHeads::default(), EpochCaches::new())
    }

    /// The private masked preview of a removal (plan Redaction, Task 10): the state as it will
    /// read once the recorded requests `requests` are applied, built by the full builder from
    /// `Store::redaction_preview_reader`, with new caches and nothing copied from a published
    /// state. It is never published: the writer computes the authorizing batch's moves against
    /// it before the seal, and publishes a state read again after the removal instead.
    pub(crate) fn redaction_preview(&self, requests: &[Hash]) -> Result<ReadState, RdyError> {
        crate::redaction::preview_fault()?;
        let reader = self.store.redaction_preview_reader(requests)?;
        let prev = self.state.load_full();
        self.full_state(&prev, reader, &CoordHeads::default(), EpochCaches::new())
    }

    /// Publishes the open landing batch that applies the requests `requests` (D-CC90E; plan
    /// Redaction, Task 10). Before authorization: the private preview is built and the batch's
    /// tension and suspect moves are computed against it; a failure of either abandons the batch
    /// (`Store::abandon_open_batch`: nothing is sealed, the handle needs a reopen) and publishes
    /// nothing. There is no fallback that seals without the moves. Then the landing, its applies
    /// and its TRANSITION (the last data frame) are sealed together: the synced apply advances
    /// the epoch and the store erases the payloads. Last, every shared cache is replaced and an
    /// equivalent state is read again from a fresh reader of the new epoch and published; the
    /// preview's pre-seal reader is never published. A failure after the seal publishes a state
    /// that serves no content and returns its error (`E_REDACTION_PENDING` when the erasure did
    /// not finish; the reopen finishes it).
    pub(crate) fn publish_removal(&mut self, requests: &[Hash]) -> Result<(), RdyError> {
        let recheck = self.recheck.take();
        let prev = self.state.load_full();
        let rec = match self.removal_moves(&prev, requests, recheck) {
            Ok(rec) => rec,
            Err(e) => {
                self.store.abandon_open_batch();
                return Err(e);
            }
        };
        let last = match &rec {
            Some(r) if !r.is_empty() => {
                debug_assert_eq!(r.invalid(), None, "{r:?}");
                vec![r.frame()]
            }
            _ => vec![],
        };
        if let Err(e) = self.store.seal(last) {
            // a batch still open was refused before authorization: nothing may seal it later
            // without its moves (a batch that failed after its sync is no longer open)
            self.store.abandon_open_batch();
            if matches!(e, StoreError::RedactionPending) {
                let e = RdyError::from(e);
                self.publish_contentless(&prev, e.clone());
                return Err(e);
            }
            return Err(e.into());
        }
        // authorized and erased: nothing built in the old epoch is reused
        self.renew_epoch_caches();
        self.logged = None;
        match self.full_state(
            &prev,
            self.store.reader(),
            &CoordHeads::default(),
            self.epoch_caches(),
        ) {
            Ok(mut next) => {
                (next.seq, next.features) = read_state::log_end_features(&self.store);
                let next = Arc::new(next);
                if rec.is_some() {
                    // the sealed moves fold the log to this state (the preview's equivalent)
                    self.logged = Some(Arc::clone(&next));
                    self.transition_error = None;
                    self.stamp_baseline();
                }
                self.state.store(next);
                self.emit_last_batch();
                Ok(())
            }
            Err(e) => {
                self.publish_contentless(&prev, e.clone());
                self.emit_last_batch();
                Err(e)
            }
        }
    }

    /// The moves of the open removal batch, computed against the private preview of `requests`
    /// (`None` when the batch computes none). Any error, or a panic, is returned: the caller
    /// abandons the batch.
    fn removal_moves(
        &self,
        prev: &ReadState,
        requests: &[Hash],
        recheck: Option<Cause>,
    ) -> Result<Option<TransitionsV1>, RdyError> {
        let preview = self.redaction_preview(requests)?;
        let frames: Vec<(u8, Hash)> = self.store.open_batch().unwrap_or_default().to_vec();
        let Some(cause) = self.batch_cause(&frames, recheck) else {
            return Ok(None);
        };
        self.compute_moves(prev, &preview, &frames, cause, None)
            .map(Some)
    }

    /// Publishes a state that holds error `e` and nothing else: no entry, no build and no cache
    /// of an earlier state, so no read of it serves content. The shared caches start over and
    /// the logged state is dropped.
    fn publish_contentless(&mut self, prev: &ReadState, e: RdyError) {
        self.renew_epoch_caches();
        self.logged = None;
        let caches = self.epoch_caches();
        let (seq, features) = read_state::log_end_features(&self.store);
        self.state.store(Arc::new(ReadState {
            seq,
            features,
            check_records: crate::read_state::check_records(&self.store),
            canon_head: None,
            canon: Arc::new(Entry::new(None, None, None, Arc::new(vec![]))),
            views: imbl::HashMap::new(),
            tags: Arc::new(vec![]),
            pack: Arc::clone(&self.pack),
            areas: Arc::clone(&self.areas),
            rules: StateRules::Loaded(Arc::clone(&self.rules)),
            root: Arc::clone(&prev.root),
            reads_files: prev.reads_files,
            explicit_base: prev.explicit_base,
            name: Arc::clone(&prev.name),
            description: prev.description.clone(),
            require_up_to_date: prev.require_up_to_date,
            idle_days: prev.idle_days,
            coverage_target: prev.coverage_target,
            coverage_gate: prev.coverage_gate,
            propose_cadence: prev.propose_cadence,
            propose_changes: prev.propose_changes,
            decisions_home: prev.decisions_home.clone(),
            site_base_path: prev.site_base_path.clone(),
            reader: self.store.reader(),
            as_of: caches.as_of,
            vpos: caches.vpos,
            proposal_touched: caches.proposal_touched,
            canon_step_cache: caches.canon_step_cache,
            inflight_cell: Arc::default(),
            coord_heads: Arc::default(),
            foreign: Arc::default(),
            plan_heads: Default::default(),
            retirement_origins: Arc::default(),
            coord: OnceLock::new(),
            tensions: Arc::default(),
            dismissals: Arc::default(),
            mention_dismissals: Arc::default(),
            semantic: Arc::default(),
            lease_ttl_ms: prev.lease_ttl_ms,
            coverage_memo: Default::default(),
            memo: Default::default(),
            history: Arc::new(crate::partial_history::HistoryCell::capture(
                &self.store.reader(),
            )),
            detectors: self.detectors,
            error: Some(e),
        }));
    }

    /// Republishes a state with every cell empty (`Delta::Full`). Never fails: an error in
    /// reading the heads is kept in the state and returned by its reads. As-of builds are shared
    /// across states and kept. Call it after writing to the store outside the engine.
    /// The publish logs what moved since the last logged state (cause `recheck`). When the
    /// published state is the logged one, no batch is open, and the pack and the detectors are
    /// the ones it was published with, the full publish reads what that state read, so it
    /// computes nothing: the log already folds to its open sets, and the new state takes the
    /// logged state's tension set (the same set, as a write leaves it built), so the next write
    /// carries it (plan M2e2), and becomes the logged state, so a run of invalidates computes
    /// nothing. Every other cell starts empty.
    pub fn invalidate(&mut self) {
        let st = self.state.load_full();
        let folded = self.logged.as_ref().is_some_and(|l| Arc::ptr_eq(l, &st))
            && self.store.open_batch().is_none()
            && Arc::ptr_eq(&st.pack, &self.pack)
            && std::ptr::eq(st.detectors, self.detectors);
        let set = folded.then(|| st.tensions_without_build()).flatten();
        drop(st);
        if !folded {
            self.recheck = Some(Cause::Recheck);
        }
        if self.publish(Delta::Full).is_err() || !folded {
            return;
        }
        // the new state reads what the logged one read, so it is the logged state now: the next
        // invalidate folds too, instead of logging a recheck that builds the whole set
        let next = self.state.load_full();
        if let Some(set) = set {
            next.tensions.keep(set);
        }
        self.logged = Some(next);
    }

    /// Publishes the state after a batch that moves canon, or a view, to a chain that does not
    /// extend the one this state read (a replay's commit, or a take of another chain). The open
    /// batch's canon move commits with its membership update, so the index is current; what an
    /// older chain built is not: the as-of entries, the version positions and canon's version
    /// steps are dropped first. Then one state is read whole from the store and published, and
    /// the batch is sealed with the moves it logs, as every publish does. A failure is the
    /// publish's.
    #[allow(dead_code)]
    pub(crate) fn publish_chain_moved(&mut self) -> Result<(), RdyError> {
        self.as_of.clear();
        *self.vpos.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
        self.canon_step_cache.clear();
        self.recheck = Some(Cause::Recheck);
        self.publish(Delta::Full)
    }

    /// [`Rdy::publish_chain_moved`] after a pull that moved canon forward from `from` by the
    /// landings whose ops, oldest landing first, are `ops`: the open batch holds the canon move.
    /// The state is read whole as a chain move reads it. Its tension set carries from the
    /// logged state's built set across `ops`, as a landing's carries
    /// ([`TensionCell::after_landing`]), when that state read canon at `from` and reads
    /// everything else the set reads as the new state does ([`Rdy::forward_tensions`]); else
    /// it is built in full on first read. A carried set equals a build, so the batch logs the
    /// same moves either way; the carry's cost follows the landings, not the store. The first
    /// batch after open has no logged state to carry from and builds in full.
    pub(crate) fn publish_fast_forward(
        &mut self,
        from: Hash,
        ops: Vec<Op>,
    ) -> Result<(), RdyError> {
        self.as_of.clear();
        *self.vpos.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
        self.canon_step_cache.clear();
        self.recheck = Some(Cause::Recheck);
        self.publish_carrying(Delta::Full, Some((from, ops)))
            .map(drop)
    }

    /// The tension cell of `next`, a full state read after a fast forward of canon from `from`
    /// by `ops`, that carries the logged state's built set across `ops`; `None` (a full build on
    /// first read) unless the logged state read canon at `from`, holds no error, and reads what
    /// the set reads besides canon and the in-flight changes as `next` does: the same pack,
    /// detectors and areas, the same coordination refs, the same delivered foreign sources, the
    /// same open semantic tensions, and a complete history (a step carry covers a change of
    /// the in-flight changes or their views itself).
    fn forward_tensions(
        &self,
        next: &ReadState,
        from: Hash,
        ops: Vec<Op>,
    ) -> Result<Option<Arc<TensionCell>>, RdyError> {
        let Some(base) = self.logged.as_deref() else {
            return Ok(None);
        };
        if !self.forward_holds(base, next, from)? {
            return Ok(None);
        }
        Ok(base
            .tensions_without_build()
            .map(|set| Arc::new(TensionCell::after_landing(set, ops))))
    }

    /// Whether `base`, a state that read canon at `from`, reads what a tension set reads besides
    /// canon and the in-flight changes as `next` does ([`Rdy::forward_tensions`]).
    fn forward_holds(
        &self,
        base: &ReadState,
        next: &ReadState,
        from: Hash,
    ) -> Result<bool, RdyError> {
        let same = base.error.is_none()
            && next.error.is_none()
            && base.canon_head == Some(from)
            && Arc::ptr_eq(&base.pack, &next.pack)
            && std::ptr::eq(base.detectors, next.detectors)
            && Arc::ptr_eq(&base.areas, &next.areas)
            && base.coord_heads == next.coord_heads
            && base.history_frontier()?.is_none()
            && next.history_frontier()?.is_none()
            && same_semantic_tensions(&base.semantic, next.reader())?;
        if !same {
            return Ok(false);
        }
        let foreign = crate::foreign::ForeignState::after(&base.foreign, next.reader(), next.seq)?;
        Ok(Arc::ptr_eq(&foreign, &base.foreign))
    }

    /// Test hook: takes the logged state, the state the next batch's moves are computed from
    /// (task accounting of retained memory: a test drops it to read what it alone held). The
    /// next batch then logs its moves as the first batch after open does.
    #[doc(hidden)]
    pub fn take_logged_for_tests(&mut self) -> Option<Arc<ReadState>> {
        self.logged.take()
    }

    /// Test hook: seals an open batch and publishes one state read whole from the store, as a
    /// reindex does but on the same index and with every cache kept (task accounting of
    /// retained memory: what the published state alone held is what this frees, before any
    /// read builds the new one).
    #[doc(hidden)]
    pub fn republish_for_tests(&mut self) -> Result<(), RdyError> {
        self.seal_open()?;
        self.recheck = Some(Cause::Recheck);
        self.publish(Delta::Full)
    }

    /// Test hook: publishes, in the published state's place, a copy of it with the cells of
    /// kind `kind` empty (one of [`ReadState::CELL_KINDS`]; none: a copy that keeps every cell),
    /// on the same index and with every cache kept ([`ReadState::emptied_for_tests`]). The logged
    /// state follows when it is the published one. Task accounting of retained memory: what the
    /// published state's cells of one kind alone held is what this frees. No result changes:
    /// each empty cell is built again on its next read.
    #[doc(hidden)]
    pub fn publish_emptied_for_tests(&mut self, kind: Option<&str>) {
        let old = self.read();
        let next = Arc::new(old.emptied_for_tests(kind));
        if self.logged.as_ref().is_some_and(|l| Arc::ptr_eq(l, &old)) {
            self.logged = Some(Arc::clone(&next));
        }
        drop(old);
        self.state.store(next);
    }

    /// Rebuilds the store's index from its log (an open batch is sealed first) and republishes
    /// the state on the new index; the publish logs what moved since the last logged state
    /// (cause `recheck`).
    pub fn reindex(&mut self) -> Result<(), RdyError> {
        self.seal_open()?;
        self.store.reindex()?;
        self.canon_step_cache.clear();
        self.recheck = Some(Cause::Recheck);
        self.publish(Delta::Full)
    }
}

/// Whether `semantic` holds exactly the open semantic tensions `reader` holds, each at the same
/// version (what the semantic kind reads of the semantic state).
fn same_semantic_tensions(
    semantic: &SemanticState,
    reader: &StoreReader,
) -> Result<bool, RdyError> {
    let held = reader.semantic_tensions()?;
    Ok(held.len() == semantic.tensions().count()
        && held
            .iter()
            .all(|(key, version)| semantic.tension(key).is_some_and(|t| t.version == *version)))
}

/// An unbuilt entry for view `name` as `reader` holds it (head and set read together); None if
/// the view has no ref.
fn view_entry_in(reader: &StoreReader, name: &str) -> Result<Option<Entry>, RdyError> {
    let Some(head) = reader.view_head(name)? else {
        return Ok(None);
    };
    let included = reader.included_at(name, &head)?;
    Ok(Some(Entry::new(
        Some(name.to_string()),
        head.base,
        Some(head),
        included,
    )))
}

/// The version tags `reader` holds, in version order: each `tag/` ref whose record names a
/// version (as `Rdy::version_tags` reads them).
fn tags_in(reader: &StoreReader) -> Result<Vec<(semver::Version, Tag)>, RdyError> {
    let mut out: Vec<(semver::Version, Tag)> = reader
        .refs_with_prefix("tag/")?
        .into_iter()
        .filter_map(|(_, value)| {
            let bytes = <[u8; 32]>::try_from(value.as_slice()).ok()?;
            let t = reader.read_tag(&Hash(bytes)).ok()?;
            crate::version::parse_version(&t.name).ok().map(|v| (v, t))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp_precedence(&b.0));
    Ok(out)
}

/// Whether one of `ops` writes a block that `conflicts` (a merge's, in block-id order) holds a
/// conflict on.
fn writes_a_conflict(conflicts: &[rdy_store::merge::Conflict], ops: &[rdy_model::Op]) -> bool {
    ops.iter().any(|op| {
        conflicts
            .binary_search_by(|c| c.block.cmp(op.block_id()))
            .is_ok()
    })
}
