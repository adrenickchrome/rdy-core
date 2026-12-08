//! The per-state memos of the gate's landing reads. One propose reads the landing of the same
//! changes onto the same canon several times: its change plan, the readiness checks and the
//! reach of its assessment (D-ME2HD, one readiness function). A [`ReadState`] is immutable, so
//! each of these reads gives the same result every time on one state. A memo keeps that result
//! for its own state only:
//! - every key holds every input of its read that can differ between calls on one state;
//! - only an `Ok` result is kept, so an error is computed again (and worded by its caller);
//! - each memo holds at most [`READ_MEMO_SLOTS`] entries, and drops the least recently used one
//!   first;
//! - a publish builds the next state with empty memos, so a memo never outlives its state or
//!   crosses a write; with one exception (D-Z0EMP): a publish whose batch holds only frames no
//!   landing detection reads, onto a state whose detection inputs are the same objects
//!   ([`LandingInputs`]), keeps the landing memo's entries ([`ReadMemo::keeping_landing`]). Its
//!   other memos start empty and it has an id of its own.
//!
//! [`ReadState`]: crate::ReadState

use super::{CoordHeads, Entry, InflightCell, ReadState, StateRules};
use crate::Materialized;
use crate::check::rules::CompiledRules;
use crate::foreign::ForeignState;
use crate::semantic::state::SemanticState;
use crate::session::Scope;
use crate::tensions::{Detector, Tension};
use rdy_model::{BlockId, Hash};
use rdy_schema::{AreaMatcher, Issue, Pack};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The most entries one memo holds. A propose reads one change list, and the gate reads at most
/// two (with and without rdy's key change); the rest is room for a reader that lists several
/// proposals on one state.
pub(crate) const READ_MEMO_SLOTS: usize = 8;

/// The id of the next state's memos.
static NEXT_STATE_ID: AtomicU64 = AtomicU64::new(1);

/// The memos of one state.
pub(crate) struct ReadMemo {
    /// This state's id, unique in the process: a plan computed on one state is used on that
    /// state only (`plan::compute::CarriedPlan`).
    pub(crate) id: u64,
    /// `ReadState::landing_order` and `gate::prospective`: the merge's applied order onto canon
    /// of the changes with these ids, when the merge succeeds.
    pub(crate) order: Slots<Vec<Hash>, Arc<Vec<usize>>>,
    /// `gate::prospective`: the canon that landing the changes with these ids gives.
    pub(crate) prospective: Slots<Vec<Hash>, Arc<Materialized>>,
    /// `gate::prospective_issues_of`: the issues of that canon.
    pub(crate) issues: Slots<Vec<Hash>, Arc<Vec<Issue>>>,
    /// `ReadState::landing_detect_in` with the state's own detectors.
    pub(crate) landing: Slots<LandingKey, Arc<Vec<Arc<Tension>>>>,
}

impl Default for ReadMemo {
    fn default() -> ReadMemo {
        ReadMemo {
            id: NEXT_STATE_ID.fetch_add(1, Ordering::Relaxed),
            order: Slots::default(),
            prospective: Slots::default(),
            issues: Slots::default(),
            landing: Slots::default(),
        }
    }
}

impl ReadMemo {
    /// How many entries the memos hold together (each at most [`READ_MEMO_SLOTS`]).
    pub(crate) fn held(&self) -> usize {
        self.order.held() + self.prospective.held() + self.issues.held() + self.landing.held()
    }

    /// Tests only (`ReadState::release_cache_for_tests`): empties every memo.
    pub(crate) fn release(&self) {
        self.order.release();
        self.prospective.release();
        self.issues.release();
        self.landing.release();
    }

    /// The memos of a state a publish builds from the state whose memos are `prev`, when the
    /// publish moved no input of a landing detection ([`LandingInputs`]): `prev`'s landing
    /// entries, each under its whole key, in their order of use; every other memo empty, and an
    /// id of its own. Only `Ok` results are held, so no error is kept.
    pub(crate) fn keeping_landing(prev: &ReadMemo) -> ReadMemo {
        let next = ReadMemo::default();
        *next.landing.lock() = prev.landing.lock().clone();
        next
    }
}

/// The inputs of a state's landing detections besides each detection's key ([`LandingKey`]),
/// by identity: canon's head and its build, every view's entry (its merge), the in-flight set
/// and its build, the coordination refs (the alternative sets), the pack, its areas and its
/// rules, the detectors (this rdy's build), the foreign state, the verdicts and semantic
/// tensions, and the dismissals. A publish shares each object it carries with the state before,
/// and builds a new one for each it re-reads; two states whose inputs are the same objects give
/// every landing detection the same result. An input whose identity is not known (a state with
/// an error, rules compiled for a candidate) is never the same.
pub(crate) struct LandingInputs<'s> {
    canon_head: Option<Hash>,
    canon: &'s Arc<Entry>,
    views: &'s imbl::HashMap<String, Arc<Entry>>,
    inflight: &'s Arc<InflightCell>,
    coord: &'s Arc<CoordHeads>,
    pack: &'s Arc<Pack>,
    areas: &'s Arc<AreaMatcher>,
    rules: Option<&'s Arc<CompiledRules>>,
    detectors: &'static [&'static dyn Detector],
    foreign: &'s Arc<ForeignState>,
    semantic: &'s Arc<SemanticState>,
    dismissals: &'s Arc<imbl::OrdMap<Hash, Hash>>,
    mention_dismissals: &'s Arc<imbl::OrdMap<(BlockId, BlockId), Hash>>,
    error: bool,
}

impl<'s> LandingInputs<'s> {
    /// The landing inputs of `st`.
    pub(crate) fn of(st: &'s ReadState) -> LandingInputs<'s> {
        LandingInputs {
            canon_head: st.canon_head,
            canon: &st.canon,
            views: &st.views,
            inflight: &st.inflight_cell,
            coord: &st.coord_heads,
            pack: &st.pack,
            areas: &st.areas,
            rules: match &st.rules {
                StateRules::Loaded(r) => Some(r),
                StateRules::Given(_) => None,
            },
            detectors: st.detectors,
            foreign: &st.foreign,
            semantic: &st.semantic,
            dismissals: &st.dismissals,
            mention_dismissals: &st.mention_dismissals,
            error: st.error.is_some(),
        }
    }

    /// Whether `self` and `other` are the same inputs: each the same object (each view's entry
    /// under the same name), and neither with an input whose identity is not known.
    pub(crate) fn same(&self, other: &LandingInputs<'_>) -> bool {
        let views = self.views.len() == other.views.len()
            && self
                .views
                .iter()
                .all(|(n, e)| other.views.get(n).is_some_and(|o| Arc::ptr_eq(e, o)));
        !self.error
            && !other.error
            && self.canon_head == other.canon_head
            && Arc::ptr_eq(self.canon, other.canon)
            && views
            && Arc::ptr_eq(self.inflight, other.inflight)
            && Arc::ptr_eq(self.coord, other.coord)
            && Arc::ptr_eq(self.pack, other.pack)
            && Arc::ptr_eq(self.areas, other.areas)
            && matches!((self.rules, other.rules), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
            && std::ptr::addr_eq(self.detectors.as_ptr(), other.detectors.as_ptr())
            && self.detectors.len() == other.detectors.len()
            && Arc::ptr_eq(self.foreign, other.foreign)
            && Arc::ptr_eq(self.semantic, other.semantic)
            && Arc::ptr_eq(self.dismissals, other.dismissals)
            && Arc::ptr_eq(self.mention_dismissals, other.mention_dismissals)
    }
}

/// What one landing detection reads besides the state and its detectors: the proposing view, the
/// ids of the changes it judges, the ids of the changes it applies, their applied order, and the
/// canon it runs on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LandingKey {
    pub(crate) view: String,
    pub(crate) changes: Vec<Hash>,
    pub(crate) read: Vec<Hash>,
    pub(crate) applied: Vec<usize>,
    pub(crate) canon: Scope,
}

/// One memo: at most [`READ_MEMO_SLOTS`] (key, value) entries, the least recently used at the
/// front. No lock is held while a value is computed.
pub(crate) struct Slots<K, V>(Mutex<VecDeque<(K, V)>>);

impl<K, V> Default for Slots<K, V> {
    fn default() -> Slots<K, V> {
        Slots(Mutex::new(VecDeque::new()))
    }
}

impl<K: PartialEq, V: Clone> Slots<K, V> {
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<(K, V)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many entries it holds.
    pub(crate) fn held(&self) -> usize {
        self.lock().len()
    }

    /// Drops every entry and the list's room.
    pub(crate) fn release(&self) {
        *self.lock() = VecDeque::new();
    }

    /// The value for `key`, marked most recently used.
    pub(crate) fn get(&self, key: &K) -> Option<V> {
        let mut slots = self.lock();
        let at = slots.iter().position(|(k, _)| k == key)?;
        let hit = slots.remove(at)?;
        let v = hit.1.clone();
        slots.push_back(hit);
        Some(v)
    }

    /// Keeps `value` for `key` as the most recently used entry, in place of an entry for the same
    /// key, and drops the least recently used beyond the cap.
    pub(crate) fn put(&self, key: K, value: V) {
        let mut slots = self.lock();
        slots.retain(|(k, _)| k != &key);
        slots.push_back((key, value));
        while slots.len() > READ_MEMO_SLOTS {
            slots.pop_front();
        }
    }

    /// The value for `key`, computed by `f` and kept when it is not held. An error is returned
    /// and not kept.
    pub(crate) fn get_or_try<E>(&self, key: K, f: impl FnOnce() -> Result<V, E>) -> Result<V, E> {
        if let Some(v) = self.get(&key) {
            return Ok(v);
        }
        let v = f()?;
        self.put(key, v.clone());
        Ok(v)
    }

    /// How many entries it holds.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

/// QA only: walks the tensions of one landing detection.
#[cfg(feature = "qa-memory-census")]
pub(crate) type TensionWalk<'a> =
    dyn FnMut(&mut dyn rdy_graph::census::Visit, &Arc<Vec<Arc<Tension>>>) + 'a;

#[cfg(feature = "qa-memory-census")]
impl ReadMemo {
    /// QA only: the four memos' entries. `input` walks a prospective canon and a landing
    /// detection's tensions.
    pub(crate) fn census(
        &self,
        v: &mut dyn rdy_graph::census::Visit,
        canon: &mut dyn FnMut(&mut dyn rdy_graph::census::Visit, &Arc<Materialized>),
        tensions: &mut TensionWalk<'_>,
    ) {
        use rdy_graph::census::*;
        let order = self.order.lock();
        deque_room(v, &order);
        for (changes, applied) in order.iter() {
            vec_room(v, changes);
            if arc(v, applied) {
                vec_room(v, applied);
            }
        }
        let prospective = self.prospective.lock();
        deque_room(v, &prospective);
        for (changes, m) in prospective.iter() {
            vec_room(v, changes);
            canon(v, m);
        }
        let issues = self.issues.lock();
        deque_room(v, &issues);
        for (changes, list) in issues.iter() {
            vec_room(v, changes);
            if arc(v, list) && vec_room(v, list) {
                for i in list.iter() {
                    string(v, &i.message);
                    string(v, &i.fix);
                    if let Some(block) = &i.block {
                        text(v, block.as_str());
                    }
                }
            }
        }
        let landing = self.landing.lock();
        deque_room(v, &landing);
        for (key, found) in landing.iter() {
            string(v, &key.view);
            vec_room(v, &key.changes);
            vec_room(v, &key.read);
            vec_room(v, &key.applied);
            tensions(v, found);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgperf_slots_keep_at_most_the_cap_and_drop_the_least_recently_used() {
        let s: Slots<usize, usize> = Slots::default();
        for k in 0..READ_MEMO_SLOTS {
            s.put(k, k * 10);
        }
        // a read marks 0 used, so 1 is the least recently used
        assert_eq!(s.get(&0), Some(0));
        s.put(READ_MEMO_SLOTS, 1);
        assert_eq!(s.len(), READ_MEMO_SLOTS);
        assert_eq!(s.get(&1), None);
        assert_eq!(s.get(&0), Some(0));
        // a second put for one key replaces its entry
        s.put(0, 7);
        assert_eq!(s.get(&0), Some(7));
        assert_eq!(s.len(), READ_MEMO_SLOTS);
    }

    #[test]
    fn rgperf_slots_keep_no_error() {
        let s: Slots<u8, u8> = Slots::default();
        assert_eq!(s.get_or_try(1, || Err::<u8, &str>("no")), Err("no"));
        assert_eq!(s.len(), 0);
        assert_eq!(s.get_or_try(1, || Ok::<u8, &str>(2)), Ok(2));
        // kept: the second call does not compute
        assert_eq!(s.get_or_try(1, || Err::<u8, &str>("not called")), Ok(2));
    }

    #[test]
    fn rgperf_each_state_has_its_own_id() {
        let (a, b) = (ReadMemo::default(), ReadMemo::default());
        assert_ne!(a.id, b.id);
    }

    fn key(view: &str, canon: Scope) -> LandingKey {
        LandingKey {
            view: view.into(),
            changes: vec![Hash([1; 32]), Hash([2; 32])],
            read: vec![Hash([1; 32]), Hash([2; 32])],
            applied: vec![1, 0],
            canon,
        }
    }

    /// r6808: a kept landing memo holds each entry under its whole key, holds no more than the
    /// cap, and is a new state's: its own id, every other memo empty.
    #[test]
    fn r6808_keeping_landing_keeps_each_key_whole() {
        let prev = ReadMemo::default();
        let k = key("a", Scope::Canon);
        let found: Arc<Vec<Arc<Tension>>> = Arc::new(vec![]);
        prev.landing.put(k.clone(), Arc::clone(&found));
        prev.order.put(k.changes.clone(), Arc::new(vec![1, 0]));
        prev.issues.put(k.changes.clone(), Arc::new(vec![]));
        let next = ReadMemo::keeping_landing(&prev);
        assert_ne!(next.id, prev.id);
        assert!(
            next.landing
                .get(&k)
                .is_some_and(|v| Arc::ptr_eq(&v, &found))
        );
        let others = [
            LandingKey {
                view: "b".into(),
                ..k.clone()
            },
            LandingKey {
                changes: vec![Hash([1; 32])],
                ..k.clone()
            },
            LandingKey {
                read: vec![Hash([2; 32]), Hash([1; 32])],
                ..k.clone()
            },
            LandingKey {
                applied: vec![0, 1],
                ..k.clone()
            },
            key("a", Scope::At(Hash([9; 32]))),
        ];
        for o in &others {
            assert!(next.landing.get(o).is_none(), "{o:?}");
        }
        assert_eq!(
            (next.order.len(), next.prospective.len(), next.issues.len()),
            (0, 0, 0)
        );
        for n in 0..2 * READ_MEMO_SLOTS {
            prev.landing
                .put(key(&n.to_string(), Scope::Canon), Arc::clone(&found));
        }
        assert_eq!(
            ReadMemo::keeping_landing(&prev).landing.len(),
            READ_MEMO_SLOTS
        );
    }

    /// r6808: two states' landing inputs are the same only when every input is the same object;
    /// each one that differs, or is not known, makes them differ.
    #[test]
    fn r6808_each_landing_input_tells_states_apart() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = crate::Rdy::init(da.path(), "rdy-standard").unwrap();
        let b = crate::Rdy::init(db.path(), "rdy-standard").unwrap();
        let (sa, sb) = (a.read(), b.read());
        let base = || LandingInputs::of(&sa);
        let other = LandingInputs::of(&sb);
        assert!(base().same(&base()));
        let views = sa.views.update("v".into(), Arc::clone(&sa.canon));
        let pack = Arc::new((*sa.pack).clone());
        let areas = Arc::new((*sa.areas).clone());
        let detectors: &'static [&'static dyn Detector] = sa.detectors;
        let fewer = &detectors[..detectors.len() - 1];
        let variants = [
            (
                "canon head",
                LandingInputs {
                    canon_head: Some(Hash([7; 32])),
                    ..base()
                },
            ),
            (
                "canon",
                LandingInputs {
                    canon: other.canon,
                    ..base()
                },
            ),
            (
                "views",
                LandingInputs {
                    views: &views,
                    ..base()
                },
            ),
            (
                "in flight",
                LandingInputs {
                    inflight: other.inflight,
                    ..base()
                },
            ),
            (
                "coordination",
                LandingInputs {
                    coord: other.coord,
                    ..base()
                },
            ),
            (
                "pack",
                LandingInputs {
                    pack: &pack,
                    ..base()
                },
            ),
            (
                "areas",
                LandingInputs {
                    areas: &areas,
                    ..base()
                },
            ),
            (
                "rules",
                LandingInputs {
                    rules: other.rules,
                    ..base()
                },
            ),
            (
                "rules not known",
                LandingInputs {
                    rules: None,
                    ..base()
                },
            ),
            (
                "detectors",
                LandingInputs {
                    detectors: fewer,
                    ..base()
                },
            ),
            (
                "foreign",
                LandingInputs {
                    foreign: other.foreign,
                    ..base()
                },
            ),
            (
                "semantic",
                LandingInputs {
                    semantic: other.semantic,
                    ..base()
                },
            ),
            (
                "dismissals",
                LandingInputs {
                    dismissals: other.dismissals,
                    ..base()
                },
            ),
            (
                "mention dismissals",
                LandingInputs {
                    mention_dismissals: other.mention_dismissals,
                    ..base()
                },
            ),
            (
                "error",
                LandingInputs {
                    error: true,
                    ..base()
                },
            ),
        ];
        for (what, v) in &variants {
            assert!(!v.same(&base()) && !base().same(v), "{what}");
        }
    }
}
