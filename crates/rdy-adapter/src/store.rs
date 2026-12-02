//! The store handle and its captured read snapshot.

use rdy_engine::{
    CarriedWarning, ChainEnd, CompactReport, DumpSummary, E_INTERNAL, E_NOT_FOUND, Engine,
    FsckReport, Local, Rdy, RdyError, ReadState, parse_version,
};
use rdy_model::{Hash, RepoId, Tag};
use rdy_store::OpenPolicy;
use rdy_store::format::{RdyVersion, StoreFeatures};
use rdy_store::holder::StoreMode;
use rdy_store::hub_canon::{HELD_REF, REPLACED_REF, Replaced, ReplacedKind, VIEW_REF};
use rdy_store::meta::Origin;
use rdy_store::upgrade::UpgradeStep;
use rdy_store::view::ViewHead;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Who a store is (D-DAGNB, D-C8C70): its repo id and, for a clone, where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub repo_id: RepoId,
    pub origin: Option<Origin>,
}

/// One open project store. It owns the project's `Local` (so the existing exclusive store lock,
/// sealing and recovery apply unchanged) and is not `Clone`.
pub struct StoreHandle {
    local: Local,
    /// The directory a removal push's landing-check scratch is made in
    /// ([`StoreHandle::set_check_dir`]), shared with the handle's snapshots.
    check_dir: CheckDir,
}

/// The directory setting of [`StoreHandle::set_check_dir`]: none is the system's temporary
/// directory.
pub(crate) type CheckDir = Arc<Mutex<Option<PathBuf>>>;

impl StoreHandle {
    /// Opens the project at `project`. A project that is open elsewhere is `E_LOCKED`. A store
    /// that needs an upgrade is `E_STORE_FORMAT` (`the store needs an upgrade before it can
    /// open`), refused before any file changes: an open never upgrades (D-WWAK7), and the host
    /// runs [`crate::maintenance::upgrade`] first. A store with an unknown read-only feature
    /// opens for reads only. Every other open error passes through unchanged.
    pub fn open(project: &Path) -> Result<Self, RdyError> {
        Ok(StoreHandle {
            local: Local::open_with_policy(project, OpenPolicy::RequireCurrent)?,
            check_dir: CheckDir::default(),
        })
    }

    /// Test hook: [`StoreHandle::open`] or [`StoreHandle::open_holder`] (`mode`) with the
    /// upgrade steps `registry` in place of this rdy's. It always requires a current store. No
    /// product path reaches it.
    #[doc(hidden)]
    pub fn open_with_registry_for_tests(
        root: &Path,
        mode: StoreMode,
        registry: &[UpgradeStep],
    ) -> Result<Self, RdyError> {
        Ok(StoreHandle {
            local: Local::new(Rdy::open_with_registry_for_tests(
                root,
                mode,
                OpenPolicy::RequireCurrent,
                registry,
            )?),
            check_dir: CheckDir::default(),
        })
    }

    /// Creates the holder at `root` for `repo_id` (D-BPYN8) and holds it open: one durable batch
    /// with the store format, the repo id and the holder mode, and nothing else on disk (no
    /// config, pack directory or settings). A directory that already holds a store is refused
    /// and left as it was.
    pub fn create_holder(root: &Path, repo_id: RepoId) -> Result<Self, RdyError> {
        Ok(StoreHandle {
            local: Local::new(Rdy::create_holder(root, repo_id)?),
            check_dir: CheckDir::default(),
        })
    }

    /// Opens the holder at `root` through the existing exclusive lock, with the policy of
    /// [`StoreHandle::open`]: a store that needs an upgrade is `E_STORE_FORMAT`, and an unknown
    /// read-only feature gives a read-only handle. A project store there is refused (`this
    /// store is a project`); no config, pack or settings file is read.
    pub fn open_holder(root: &Path) -> Result<Self, RdyError> {
        Ok(StoreHandle {
            local: Local::new(Rdy::open_holder_with_policy(
                root,
                OpenPolicy::RequireCurrent,
            )?),
            check_dir: CheckDir::default(),
        })
    }

    /// Writes the store's current published state as a dump to `out`, through the lock this
    /// handle already holds: the store is not opened a second time. A project's dump carries
    /// its project files; a holder's carries none. `out` must not exist.
    pub fn dump(&self, out: &Path) -> Result<DumpSummary, RdyError> {
        // one captured state: the dump ends where that state ends, whatever is written meanwhile
        self.local.read().dump(out)
    }

    /// Writes the increment after `prev`, the chain end of an earlier dump or increment of this
    /// store (`DumpSummary::chain_end`), to `out`: the sealed batches after it, up to the store's
    /// current published state, captured once, through the lock this handle already holds. A
    /// predecessor that does not fit this store is `E_DUMP_CHAIN`, naming it `previous dump`.
    /// When the store has no batch after `prev`, no file is written and the summary has no
    /// `out`.
    pub fn dump_after(&self, prev: &ChainEnd, out: &Path) -> Result<DumpSummary, RdyError> {
        // one captured state, as `dump` takes it
        self.local.read().dump_after(prev, out)
    }

    /// Checks the store with the engine's own `fsck`, by mode (a holder checks each tag's own
    /// history). It reads under the lock and emits no batch.
    pub fn fsck(&self) -> Result<FsckReport, RdyError> {
        self.local.inspect(|rdy| rdy.fsck())
    }

    /// Frees the disk space of the store's removed payloads and reports the log's bytes
    /// (D-4YRQ4). It runs under the lock, so a write through this handle waits for it, and it
    /// appends no batch and publishes nothing: no frame moves and every read stays the same. A
    /// file system that cannot punch is a note in the report, not an error. A follower or a
    /// read-only store refuses.
    pub fn compact(&self) -> Result<CompactReport, RdyError> {
        self.local.inspect(|rdy| rdy.compact(false))
    }

    /// The carried-removal warnings (`W_STOP_BEFORE_REDACTION`) of the store now, in the log's
    /// order: one per carried record while a span of it still holds its payload (D-QF2HQ). It
    /// captures one state under the lock and derives them from the log and the current mask,
    /// with no full check (D-0VG72); a holder's warning ends when its takes have removed every
    /// held payload of the record. The fix text follows the store's mode.
    pub fn redaction_warnings(&self) -> Result<Vec<CarriedWarning>, RdyError> {
        self.local.inspect(|rdy| rdy.read().carried_warnings())
    }

    /// A read snapshot: the published state, the identity, the canon head, every `tag/*`,
    /// `view/*` and `held/*` ref and the store's minimum rdy, all taken together under the
    /// store's lock, so no write falls between them.
    pub fn snapshot(&self) -> Result<Snapshot, RdyError> {
        let mut snap = self.local.inspect(|rdy| snapshot_of(rdy.read()))?;
        snap.check_dir = Arc::clone(&self.check_dir);
        Ok(snap)
    }

    /// Sets the directory where the landing check of a push that carries a removal makes its
    /// scratch holder (D-ZNZZK, O3): a private `rdy-landing-check-*` directory, removed when
    /// the checked quarantine drops. Every other push is checked in memory and writes no file
    /// there, unless the holder moved since the snapshot that checked it (see [`crate::sync`]).
    /// The default is the system's temporary directory. The setting holds for this
    /// handle's snapshots, those taken before the call included, from their next scratch on.
    /// The directory must exist when a scratch is made: a missing one fails that check with
    /// `E_IO`.
    pub fn set_check_dir(&self, dir: &Path) {
        *self.check_dir.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.to_path_buf());
    }

    /// Takes the batch files `batches` of one upload for the publication `target` into this
    /// holder: the closure, its approved removals and the tag in one sealed batch, or nothing
    /// (`crate::take`). The files may come in any order and repeat each other. The handles are
    /// cloned for the call and the files stay the caller's. A project is refused (`this store is
    /// a project`). The call takes `&self`: writes through a shared handle are ordered by the
    /// store's one writer, and `dump` and `dump_after` read one captured published state and do
    /// not wait for a take.
    pub fn take(
        &self,
        batches: &[std::fs::File],
        target: crate::take::UploadTarget,
    ) -> Result<crate::take::TakeOutcome, RdyError> {
        crate::take::take(&self.local, batches, target)
    }

    /// Takes the batch files `batches` of one upload for the publication `target` into this
    /// holder, as [`StoreHandle::take`] does, and calls the host's `verdict` once with the
    /// requested profile's facts in the root tag's snapshot, after core's checks and before
    /// anything is appended (`crate::publication_take`). A verdict that refuses returns its own
    /// error unchanged and appends nothing. The verdict runs on the writer and must not call
    /// this handle's store. The call takes `&self`, as `take` does: writes through a shared
    /// handle are ordered by the store's one writer.
    pub fn take_publication<E: Send + 'static>(
        &self,
        batches: &[std::fs::File],
        target: crate::publication_take::PublicationTarget,
        verdict: impl FnOnce(&crate::publication_take::PublicationFacts) -> Result<(), E>
        + Send
        + 'static,
    ) -> Result<
        crate::publication_take::PublicationTaken,
        crate::publication_take::PublicationRefusal<E>,
    > {
        crate::publication_take::take_publication(&self.local, batches, target, verdict)
    }

    /// The handle over `rdy`, a store this crate opened or made (a fork's new holder): it owns
    /// the store's lock from now on.
    pub(crate) fn from_rdy(rdy: Rdy) -> Self {
        StoreHandle {
            local: Local::new(rdy),
            check_dir: CheckDir::default(),
        }
    }

    /// The engine handle, so a sibling module (and its tests) can write through it.
    pub(crate) fn local(&self) -> &Local {
        &self.local
    }

    /// Closes the store cleanly, which releases its lock.
    pub fn close(self) -> Result<(), RdyError> {
        self.local.close()
    }
}

/// The snapshot of the captured `state`: its identity, canon head, every `tag/*`, `view/*` and
/// `held/*` ref, every `replaced/*` mark of a landing and the store's minimum rdy, all read through its own reader. The caller holds
/// the store's lock, so the refs and the state's log position are one point.
pub(crate) fn snapshot_of(state: Arc<ReadState>) -> Result<Snapshot, RdyError> {
    let reader = state.reader();
    let Some(repo_id) = reader.repo_id()? else {
        // a store with no repo id fails the meta check with its own text
        reader.check_meta()?;
        return Err(RdyError::new(
            E_INTERNAL,
            "the store has no repo id",
            "report this as a bug in rdy",
        ));
    };
    let identity = Identity {
        repo_id,
        origin: reader.origin()?,
    };
    let tags = reader
        .tags()?
        .into_iter()
        .map(|(name, hash, tag)| (name, (hash, tag)))
        .collect();
    let canon = state.canon_head();
    let mut views = BTreeMap::new();
    for (name, _) in reader.refs_with_prefix(VIEW_REF)? {
        let Some(view) = name.strip_prefix(VIEW_REF) else {
            continue;
        };
        if let Some(head) = reader.view_head(view)? {
            views.insert(view.to_string(), head);
        }
    }
    let mut held = Vec::new();
    for (name, _) in reader.refs_with_prefix(HELD_REF)? {
        if let Some(h) = name.strip_prefix(HELD_REF).and_then(|h| h.parse().ok()) {
            held.push(h);
        }
    }
    // a mark that does not decode is fsck's to report; a read passes it over
    let mut replaced = Vec::new();
    for (name, value) in reader.refs_with_prefix(REPLACED_REF)? {
        let landing = Replaced::decode(&value).is_ok_and(|m| m.kind == ReplacedKind::Landing);
        if let Some(h) = name.strip_prefix(REPLACED_REF).and_then(|h| h.parse().ok())
            && landing
        {
            replaced.push(h);
        }
    }
    let features = reader.store_features()?;
    Ok(Snapshot {
        state,
        identity,
        canon,
        tags,
        views,
        held,
        replaced,
        features,
        check_dir: CheckDir::default(),
    })
}

/// A read snapshot. Its tag refs are the ones captured with it: a later write never changes
/// what it answers (the reader's own refs are live, so no method here reads them).
pub struct Snapshot {
    state: Arc<ReadState>,
    identity: Identity,
    canon: Option<Hash>,
    /// Tag name (as stored) to the tag's hash and the tag, in name order.
    tags: BTreeMap<String, (Hash, Tag)>,
    /// View name to the head its `view/` ref held, in name order.
    views: BTreeMap<String, ViewHead>,
    /// The heads the `held/` refs named, in name order.
    held: Vec<Hash>,
    /// The landings the `replaced/` marks of a landing named, in name order.
    replaced: Vec<Hash>,
    /// The store's features when the snapshot was taken: they give its minimum rdy (D-4XHPH).
    features: StoreFeatures,
    /// Its handle's [`StoreHandle::set_check_dir`] setting.
    check_dir: CheckDir,
}

impl Snapshot {
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The canon head when the snapshot was taken; None before the first landing. In a holder,
    /// hub canon's tip; None before its seed.
    pub fn canon(&self) -> Option<Hash> {
        self.canon
    }

    /// The store's minimum rdy when the snapshot was taken (D-4XHPH): the highest
    /// `required_rdy` of its incompatible and read-only-compatible features, as three numbers.
    /// None when no feature qualifies. A later write never changes it.
    pub fn min_rdy(&self) -> Option<RdyVersion> {
        self.features.min_rdy()
    }

    /// The captured tags as (tag hash, tag), oldest version first (Semantic Versioning
    /// precedence, then name). A stored name that is not a version is its own error.
    pub fn tags(&self) -> Result<Vec<(Hash, Tag)>, RdyError> {
        let mut rows = Vec::with_capacity(self.tags.len());
        for (name, (hash, tag)) in &self.tags {
            rows.push((parse_version(name)?, *hash, tag.clone()));
        }
        rows.sort_by(|a, b| {
            a.0.cmp_precedence(&b.0)
                .then_with(|| a.2.name.cmp(&b.2.name))
        });
        Ok(rows.into_iter().map(|(_, hash, tag)| (hash, tag)).collect())
    }

    // The three accessors below are the crate's visibility contract: sibling modules read a
    // snapshot through them and never through its fields. Their callers arrive with those
    // modules, so a build without tests does not see a use yet.

    /// The published state the snapshot holds.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read_state(&self) -> &ReadState {
        &self.state
    }

    /// The published state the snapshot holds, shared.
    pub(crate) fn shared_state(&self) -> &Arc<ReadState> {
        &self.state
    }

    /// The directory a removal push's landing-check scratch is made in
    /// ([`StoreHandle::set_check_dir`]): the system's temporary directory unless the handle
    /// named one.
    pub(crate) fn check_dir(&self) -> PathBuf {
        self.check_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(std::env::temp_dir)
    }

    /// The captured tags by stored name.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn captured_tags(&self) -> &BTreeMap<String, (Hash, Tag)> {
        &self.tags
    }

    /// The captured view heads by name.
    pub(crate) fn captured_views(&self) -> &BTreeMap<String, ViewHead> {
        &self.views
    }

    /// The store's features when the snapshot was taken, as its manifest listed them. It reads
    /// only the snapshot, keeps no state and does no network. A feature activated later is not
    /// in it. The class of each feature is core's; a host maps it to its own words.
    pub fn features(&self) -> &StoreFeatures {
        &self.features
    }

    /// The store's features when the snapshot was taken.
    pub(crate) fn captured_features(&self) -> &StoreFeatures {
        &self.features
    }

    /// The captured `held/` heads.
    pub(crate) fn captured_held(&self) -> &[Hash] {
        &self.held
    }

    /// The heads of D-Y32MN's reach in this snapshot: the canon head, each captured tag's
    /// landing in name order, each captured `held/` head and each landing a captured `replaced/`
    /// mark names.
    pub(crate) fn reach_heads(&self) -> Vec<Hash> {
        self.canon
            .into_iter()
            .chain(self.tags.values().map(|(_, tag)| tag.landing))
            .chain(self.held.iter().copied())
            .chain(self.replaced.iter().copied())
            .collect()
    }

    /// Whether D-Y32MN's reach from this snapshot's captured refs finds landing `hash`.
    pub(crate) fn reached_landing(&self, hash: Hash) -> Result<bool, RdyError> {
        let found =
            rdy_engine::history_facts::reached(self.read_state(), &self.reach_heads(), &[hash])?;
        Ok(found.first().copied().unwrap_or(false))
    }

    /// The captured tag that names `name`'s version, as `tag:<version>` reads it: `1.2.0` finds
    /// `v1.2.0`. `E_NOT_FOUND` when the snapshot has none.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn captured_tag(&self, name: &str) -> Result<(Hash, Tag), RdyError> {
        let want = parse_version(name)?;
        for (stored, (hash, tag)) in &self.tags {
            if parse_version(stored)?.cmp_precedence(&want) == Ordering::Equal {
                return Ok((*hash, tag.clone()));
            }
        }
        Err(RdyError::new(
            E_NOT_FOUND,
            format!("no version {name}"),
            "list versions with rdy tags",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdy_engine::{Engine, Rdy, Session, SessionKind, WriteRequest};
    use rdy_model::Role;
    use serde_json::json;

    fn session(role: Role) -> Session {
        Session {
            actor: if role == Role::Approver {
                "human:founder".into()
            } else {
                "agent:a".into()
            },
            run: None,
            role,
            kind: SessionKind::Human,
        }
    }

    /// A project with one landing, closed again.
    fn landed() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
        r.write(
            &session(Role::Writer),
            WriteRequest {
                view: "work".into(),
                ops: serde_json::from_value(json!([
                    {"op": "create", "type": "doc", "fields": {"title": "T", "doc_type": "page"}}
                ]))
                .unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .unwrap();
        let p = r
            .propose(&session(Role::Writer), "work", "T", Some("test summary"))
            .unwrap();
        r.land(&session(Role::Approver), &p.id).unwrap();
        r.close().unwrap();
        dir
    }

    /// Adds the tag `name` through the handle's own `Local`.
    fn tag(handle: &StoreHandle, name: &'static str) {
        handle
            .local
            .write(Box::new(move |r| {
                r.tag(&session(Role::Approver), name, None, None)?;
                Ok(serde_json::Value::Null)
            }))
            .unwrap();
    }

    #[test]
    fn ha3_snapshot_refs_do_not_follow_later_writes() {
        let dir = landed();
        let handle = StoreHandle::open(dir.path()).unwrap();
        let before = handle.snapshot().unwrap();
        assert!(before.canon().is_some());
        assert!(before.tags().unwrap().is_empty());
        tag(&handle, "v0.1.0");
        // the older snapshot keeps its refs, though the reader's own refs are live
        assert!(before.tags().unwrap().is_empty());
        assert!(before.captured_tags().is_empty());
        assert_eq!(
            before.captured_tag("0.1.0").unwrap_err().code,
            "E_NOT_FOUND"
        );
        assert_eq!(before.read_state().reader().tags().unwrap().len(), 1);
        // a new snapshot sees it, and `0.1.0` finds `v0.1.0`
        let after = handle.snapshot().unwrap();
        let tags = after.tags().unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].1.name, "v0.1.0");
        assert_eq!(after.captured_tag("0.1.0").unwrap(), tags[0].clone());
        assert_eq!(after.identity(), before.identity());
        handle.close().unwrap();
    }

    #[test]
    fn ha3_tags_are_listed_by_version_precedence() {
        let dir = landed();
        let handle = StoreHandle::open(dir.path()).unwrap();
        // a tag must be above the newest, so they are made in order; name order differs
        for name in ["v0.2.0", "v0.10.0-rc.1", "v0.10.0"] {
            tag(&handle, name);
        }
        let names: Vec<String> = handle
            .snapshot()
            .unwrap()
            .tags()
            .unwrap()
            .into_iter()
            .map(|(_, t)| t.name)
            .collect();
        assert_eq!(names, ["v0.2.0", "v0.10.0-rc.1", "v0.10.0"]);
        handle.close().unwrap();
    }
}
