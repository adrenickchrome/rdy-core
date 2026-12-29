//! Opening, creating and closing a project: the `Rdy` handle's accessors.

use crate::config::{Config, ServeSection, SiteConfig, parse_config, read_config, site_identity};
use crate::pack_load::{load_pack, load_pack_from, read_sources};
use crate::read_state::{AsOfCache, Entry};
use crate::{
    E_ALREADY_EXISTS, E_IO, Events, OpenReport, PackFingerprint, Rdy, RdyError, ReadState,
    ServeConfig, brief, inflight, tensions, version,
};
use arc_swap::ArcSwap;
use rdy_schema::Pack;
use rdy_store::holder::StoreMode;
use rdy_store::start_lock::{ExistingLock, StartGuard};
use rdy_store::upgrade::{UpgradeReport, UpgradeStep};
use rdy_store::{OpenPolicy, Store, StoreError, layout};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) fn io(e: std::io::Error) -> RdyError {
    RdyError::new(E_IO, e.to_string(), "check file permissions and disk space")
}

/// The caches every state of one redaction epoch shares with the writer: the as-of and proposal
/// entries, the version positions, the blocks each proposal version writes, and canon's version
/// steps. A content removal starts a new set (plan Redaction, Task 10); no entry crosses epochs.
pub(crate) struct EpochCaches {
    pub(crate) as_of: Arc<AsOfCache>,
    pub(crate) vpos: Arc<Mutex<version::VposCache>>,
    pub(crate) proposal_touched: inflight::ProposalTouched,
    pub(crate) canon_step_cache: Arc<crate::history::StepCache>,
}

impl EpochCaches {
    /// An empty set.
    pub(crate) fn new() -> EpochCaches {
        EpochCaches {
            as_of: Arc::default(),
            vpos: Arc::default(),
            proposal_touched: inflight::ProposalTouched::default(),
            canon_step_cache: Arc::default(),
        }
    }
}

/// What a handle reads besides its store: the pack resolved for it with its compiled rules and its
/// lineage, the pack files' fingerprint, and the config. A project reads them from its files (`project_context`);
/// a holder's are fixed values that no file supplies (`holder::holder_context`).
pub(crate) struct Context {
    pub(crate) pack: Pack,
    /// `pack`'s rules, compiled once.
    pub(crate) rules: Arc<crate::check::rules::CompiledRules>,
    pub(crate) lineage: Vec<String>,
    pub(crate) fingerprint: PackFingerprint,
    pub(crate) config: Config,
}

/// A project's context, read from its files. Each file is read once: the config and pack are
/// loaded from the bytes the fingerprint hashed, so the watch's fingerprint is exactly what is
/// loaded. The config's own error comes first (not a project, a bad config); an unreadable pack
/// file fails the open before the store is locked. `.rdy.yaml` with no store is refused in the
/// words every path uses, after the config's and the pack's own errors.
fn project_context(project: &Path) -> Result<Context, RdyError> {
    crate::config_levels::refuse_follower(project)?;
    let context = project_file_context(project)?;
    crate::config_levels::require_project(project)?;
    Ok(context)
}

/// The context in the project files at `project`, whatever store stands beside them.
fn project_file_context(project: &Path) -> Result<Context, RdyError> {
    let sources = match read_sources(project) {
        Ok(s) => s,
        Err(e) => {
            read_config(project)?;
            return Err(e);
        }
    };
    let config = parse_config(project, &sources.config, sources.local.as_deref())?;
    let (pack, lineage) = load_pack_from(&sources.packs, &config.pack)?;
    let rules = crate::check::rules::compile_pack_rules(&pack)?;
    Ok(Context {
        pack,
        rules,
        lineage,
        fingerprint: sources.fingerprint,
        config,
    })
}

/// How an open takes the project's root lock (D-BHHAH).
pub(crate) enum RootHold {
    /// The open takes it and holds it for the life of its handle: every writable open but a
    /// daemon's.
    Take,
    /// The open takes none: a daemon's open ([`Rdy::open_under_start`]), whose daemon takes the
    /// lock itself when it binds and holds it until its drain ends. Nothing else is exempt.
    Daemon,
    /// The root lock the opener took first (an init, before it made anything): the handle holds
    /// it for its life.
    Held(rdy_store::root_lock::RootLock),
}

impl Rdy {
    pub fn init(project: &Path, pack: &str) -> Result<Rdy, RdyError> {
        crate::config_levels::refuse_follower(project)?;
        let dot = project.join(".rdy");
        let config = project.join(crate::config_levels::PROJECT_FILE);
        // init never touches an existing .rdy.yaml: without a store beside it, the refusal is
        // the text every other path gives for that state
        if crate::config_levels::is_project(project) {
            return Err(RdyError::new(
                E_ALREADY_EXISTS,
                format!("{} is already an rdy project", project.display()),
                "open the existing project, or init a different directory",
            ));
        }
        if config.exists() {
            return Err(crate::config_levels::missing_project(project));
        }
        // a store with no .rdy.yaml (the old layout): init never adopts it and never guesses
        // its pack. What is not a current-format store keeps its own refusal (fmt3), read only.
        if crate::config_levels::store_has_entry(project) {
            rdy_store::Store::check_existing(&dot.join(layout::STORE_DIR))?;
            return Err(RdyError::new(
                E_ALREADY_EXISTS,
                format!("{} has an rdy store but no .rdy.yaml", project.display()),
                "write .rdy.yaml with this project's settings (pack, name, decisions.home); rdy init does not adopt an existing store",
            ));
        }
        // D-BHHAH: init writes a store, so it takes the root lock as every writable open does, before
        // it makes anything: a project whose root lock another process holds (a writer whose
        // `.rdy` was removed under it) is E_LOCKED and gets nothing. The first handle holds it.
        let root_lock = take_root_lock(project)?;
        // dur1: .rdy and .rdy/packs are fsynced into their parents (the store adds .rdy/store)
        rdy_store::fsutil::create_dir_durable(&dot.join("packs")).map_err(io)?;
        load_pack(project, pack)?;
        // the project's start lock from here to the first open, which borrows it: no start or
        // load takes the project between the store and its config
        let entry = enter(project)?;
        // a transition baseline record left in a run directory that stood before is emptied
        // under the start lock before the new store stands, so it never names the new store.
        // A run directory where no start lock can be made has no start to race.
        crate::transition_cache::discard_record(&dot).map_err(io)?;
        // the store first: a directory there that is not empty and not a current-format store is
        // refused before the config makes this a project (fmt3)
        layout::create_project_store(&dot)?.close()?;
        let cfg = serde_yaml_ng::to_string(&Config {
            pack: pack.to_string(),
            name: None,
            description: None,
            reviews: None,
            views: None,
            decisions: None,
            serve: ServeSection::default(),
            site: SiteConfig::default(),
            coverage: None,
            propose: None,
        })
        .expect("config yaml");
        rdy_store::fsutil::write_durable(&config, cfg.as_bytes()).map_err(io)?;
        let mut r = Rdy::open_with(
            project,
            OpenPolicy::AutoUpgrade,
            None,
            entry.guard(),
            RootHold::Held(root_lock),
        )?;
        // plan M2e2: an empty store folds to no move and its state holds none, so the log is
        // reconciled here at no cost, and the first write logs only its own moves
        r.reconcile_transitions()?;
        Ok(r)
    }

    pub fn open(project: &Path) -> Result<Rdy, RdyError> {
        Rdy::open_with_policy(project, OpenPolicy::AutoUpgrade)
    }

    /// Opens `project` as the source of a port (D-G4PZX), for reading only: its project files
    /// are read as [`Rdy::open`] reads them, and its store opens through
    /// `Store::open_source_read_only`. Nothing in the project changes: no start lock is taken
    /// or created, and the store is never upgraded, reconciled or repaired. Every write through
    /// the handle refuses with E_STORE_READ_ONLY. A holder is refused as [`Rdy::open`] refuses
    /// it.
    pub fn open_source_read_only(project: &Path) -> Result<Rdy, RdyError> {
        let context = project_context(project)?;
        let store = Store::open_source_read_only(&project.join(".rdy").join(layout::STORE_DIR))?;
        if store.mode()? == StoreMode::Holder {
            return Err(crate::holder::is_a_holder());
        }
        Rdy::from_store(project, store, context)
    }

    /// Opens `project` as [`Rdy::open`] does, under `start`, the project's start lock, which the
    /// caller holds and keeps across the open (a daemon's start): the open and any upgrade it runs
    /// borrow the guard and never take that lock again. A guard of another project is `E_LOCKED`.
    pub fn open_under_start(project: &Path, start: &StartGuard) -> Result<Rdy, RdyError> {
        check_start(project, start)?;
        Rdy::open_with(
            project,
            OpenPolicy::AutoUpgrade,
            None,
            Some(start),
            RootHold::Daemon,
        )
    }

    /// Opens `project` as [`Rdy::open`] does, with upgrade policy `policy` (embedded callers):
    /// `AutoUpgrade` upgrades the store and completes the upgrade ([`Rdy::complete_upgrade`])
    /// before the handle is returned; `RequireCurrent` refuses a store that needs either with
    /// E_STORE_FORMAT, before anything is written.
    pub fn open_with_policy(project: &Path, policy: OpenPolicy) -> Result<Rdy, RdyError> {
        Rdy::open_with(project, policy, None, None, RootHold::Take)
    }

    /// Test hook: opens the project or holder (`mode`) at `root` with policy `policy` and the
    /// upgrade steps `registry` in place of this rdy's, through the same opens as
    /// [`Rdy::open_with_policy`] and [`Rdy::open_holder_with_policy`]. No CLI, MCP, config or
    /// environment path reaches it.
    #[doc(hidden)]
    pub fn open_with_registry_for_tests(
        root: &Path,
        mode: StoreMode,
        policy: OpenPolicy,
        registry: &[UpgradeStep],
    ) -> Result<Rdy, RdyError> {
        match mode {
            StoreMode::Project => {
                Rdy::open_with(root, policy, Some(registry), None, RootHold::Take)
            }
            StoreMode::Holder => {
                Rdy::open_holder_with(root, policy, Some(registry), None, RootHold::Take)
            }
        }
    }

    /// The store at `rdy_dir` (a `.rdy` directory), opened with `policy`: with this rdy's
    /// upgrade steps, or with `registry`'s (a test hook's).
    ///
    /// A writable open takes the project's root lock (D-BHHAH) and holds it for the life of the
    /// handle, as `hold` says ([`RootHold`]): only a daemon's open (`RootHold::Daemon`) takes none,
    /// because its daemon takes the root lock itself when it binds and holds it until its drain
    /// ends. A project whose root lock another process holds is `E_LOCKED`, whatever `.rdy`
    /// stands there now.
    pub(crate) fn open_store(
        rdy_dir: &Path,
        policy: OpenPolicy,
        registry: Option<&[UpgradeStep]>,
        hold: RootHold,
    ) -> Result<Store, RdyError> {
        let mut store = match registry {
            None => layout::open_project_store_with_policy(rdy_dir, policy)?,
            Some(r) => {
                Store::open_with_registry_for_tests(&rdy_dir.join(layout::STORE_DIR), policy, r)?
            }
        };
        match hold {
            RootHold::Take => store.hold_root_lock()?,
            RootHold::Daemon => {}
            RootHold::Held(lock) => store.adopt_root_lock(lock),
        }
        Ok(store)
    }

    /// Opens `project` under `lock`, the store lock the caller took and keeps (a load, from
    /// after the rename of its store until it ends), in the mode its store holds: a holder as
    /// [`Rdy::open_holder`] does, with no config or pack file read; a project as [`Rdy::open`]
    /// does, with its config read once the mode is known. A lock that is not this project's
    /// store's, or a start guard that is not its start lock, is `E_LOCKED`. The caller holds
    /// `start` and this open borrows it.
    pub(crate) fn open_locked(
        project: &Path,
        lock: &rdy_store::StoreLock,
        start: &StartGuard,
    ) -> Result<Rdy, RdyError> {
        check_start(project, start)?;
        let store = layout::open_project_store_locked(&project.join(".rdy"), lock)?;
        let mode = store.mode()?;
        let context = Rdy::context_of(project, mode)?;
        let mut r = Rdy::from_store(project, store, context)?;
        r.complete_upgrade()?;
        Ok(r)
    }

    /// The context of the project or holder (`mode`) at `project`: a holder's fixed one, or the
    /// project's, read from its config and pack files (a file that fails to load is the
    /// ordinary open's refusal).
    pub(crate) fn context_of(project: &Path, mode: StoreMode) -> Result<Context, RdyError> {
        match mode {
            StoreMode::Holder => crate::holder::holder_context(),
            StoreMode::Project => project_context(project),
        }
    }

    /// The context of a follower's project or holder (`mode`), whose store is already open and
    /// checked: as [`Rdy::context_of`], past the ordinary open's follower refusal.
    pub(crate) fn follower_context(project: &Path, mode: StoreMode) -> Result<Context, RdyError> {
        match mode {
            StoreMode::Holder => crate::holder::holder_context(),
            StoreMode::Project => project_file_context(project),
        }
    }

    /// [`Rdy::open_locked`] with `context`, resolved by the caller for `mode` before it wrote
    /// anything (an upgrade: a project that cannot open is refused before its backup). A store
    /// of another mode is the adapter refusal of [`Rdy::open`] or [`Rdy::open_holder`]. The
    /// caller holds `_start`, the project's start lock, and this reopen borrows it.
    pub(crate) fn open_locked_with(
        project: &Path,
        lock: &rdy_store::StoreLock,
        mode: StoreMode,
        context: Context,
        _start: &StartGuard,
    ) -> Result<Rdy, RdyError> {
        let store = layout::open_project_store_locked(&project.join(".rdy"), lock)?;
        match (mode, store.mode()?) {
            (StoreMode::Project, StoreMode::Holder) => return Err(crate::holder::is_a_holder()),
            (StoreMode::Holder, StoreMode::Project) => return Err(crate::holder::is_a_project()),
            _ => {}
        }
        let mut r = Rdy::from_store(project, store, context)?;
        r.complete_upgrade()?;
        Ok(r)
    }

    pub(crate) fn open_with(
        project: &Path,
        policy: OpenPolicy,
        registry: Option<&[UpgradeStep]>,
        start: Option<&StartGuard>,
        hold: RootHold,
    ) -> Result<Rdy, RdyError> {
        let context = project_context(project)?;
        // a start lock that stands is held across the open, taken before the store lock
        let mut entry = match start {
            Some(_) => None,
            None => Some(enter_open(project)?),
        };
        let store = Rdy::open_store(&project.join(".rdy"), policy, registry, hold)?;
        if let Some(entry) = &mut entry {
            entry.look(project)?;
        }
        // a holder is never read as a project: it has no canon, config or pack (D-BPYN8)
        if store.mode()? == StoreMode::Holder {
            return Err(crate::holder::is_a_holder());
        }
        let mut r = Rdy::from_store(project, store, context)?;
        r.complete_upgrade()?;
        Ok(r)
    }

    /// Completes a sealed upgrade of this handle's store (D-WWAK7), once its state is
    /// published and before any write: the receipt and the pending mirror are read through the
    /// shared format reader, the full [`Rdy::fsck`] runs (a holder's through its holder fsck:
    /// tag chains, signatures and the transition fold as well as the store's objects), then
    /// `rdy_store::upgrade::publish_checked` writes `FORMAT`. `None` when nothing is pending.
    ///
    /// A failed fsck is E_UPGRADE_FAILED with the upgrade's backup: the sealed batch and the
    /// old mirror stay, nothing is restored, and the next open runs the completion again
    /// (with no second backup or batch). A mirror that could not be written stays old or
    /// durably new; a retry is the same no-op or the same write.
    pub fn complete_upgrade(&mut self) -> Result<Option<UpgradeReport>, RdyError> {
        if !self.store.upgrade_pending() {
            return Ok(None);
        }
        let dir = self.store.dir().to_path_buf();
        let from = rdy_store::format::read_format_file(&dir)?.ok_or(StoreError::Upgrade {
            failure: rdy_store::error::UpgradeFailure::Moved,
            backup: None,
            detail: None,
        })?;
        let receipt = self
            .store
            .get_ref(rdy_store::format::REF_UPGRADE)?
            .map(|v| rdy_store::format::UpgradeReceipt::parse(&v))
            .transpose()
            .map_err(|e| StoreError::Decode(format!("meta/upgrade is not a valid receipt: {e}")))?
            .ok_or(StoreError::Upgrade {
                failure: rdy_store::error::UpgradeFailure::Moved,
                backup: None,
                detail: None,
            })?;
        let backup = dir.parent().map(|p| p.join(&receipt.backup));
        completion_point(CompletionPhase::BeforeFsck)?;
        if let Err(e) = self.fsck() {
            return Err(StoreError::Upgrade {
                failure: rdy_store::error::UpgradeFailure::FsckFailed,
                backup,
                detail: Some(e.message),
            }
            .into());
        }
        completion_point(CompletionPhase::Checked)?;
        rdy_store::upgrade::publish_checked(self.store_mut())?;
        self.store.refresh_upgrade_pending()?;
        completion_point(CompletionPhase::Published)?;
        Ok(Some(UpgradeReport {
            dry_run: false,
            changed: true,
            from,
            to: self.store.features().clone(),
            steps: receipt.steps.clone(),
            backup,
            batch: None,
            reindexed: false,
            checked: true,
            receipt: Some(receipt),
            pending: false,
        }))
    }

    /// `E_STORE_READ_ONLY` when this handle's store permits reads only, and E_STORE_FORMAT
    /// while its upgrade completion is pending: the gate every write entry runs before its
    /// closure (`Local::write`, the daemon's writer).
    pub fn ensure_writable(&self) -> Result<(), RdyError> {
        Ok(self.store.ensure_writable()?)
    }

    /// Whether this handle's store permits reads only (D-WWAK7): every write refuses with
    /// E_STORE_READ_ONLY, and closing it writes nothing.
    pub fn is_read_only(&self) -> bool {
        self.store.access() == rdy_store::format::StoreAccess::ReadOnly
    }

    /// The handle over `store`, already open, for the project or holder at `project` with
    /// `context`: the pack, its lineage and fingerprint, and the config that fill the handle's
    /// fields. The first publish reads the store's state.
    pub(crate) fn from_store(
        project: &Path,
        mut store: Store,
        context: Context,
    ) -> Result<Rdy, RdyError> {
        // plan M2e2 (D-Z0EMP): every write joins the open batch, and `publish` seals it with
        // the batch's tension and suspect moves last: one marker, one sync
        store.set_held(true)?;
        Ok(Rdy::over_store(project, store, context))
    }

    /// The handle over a follower's `store`: the same handle, with the read-only publication a
    /// follower's access gets. A failure of the first state's preparation gives the store back,
    /// with its lock, so the owner can retry.
    #[allow(clippy::result_large_err)] // the store comes back whole, with its lock
    pub(crate) fn from_follower_store(
        project: &Path,
        mut store: Store,
        context: Context,
    ) -> Result<Rdy, (RdyError, Store)> {
        if let Err(e) = store.set_held(true) {
            return Err((e.into(), store));
        }
        let r = Rdy::over_store(project, store, context);
        let failed = r.read().error.clone();
        match failed {
            None => Ok(r),
            Some(e) => {
                let Rdy { store, .. } = r;
                Err((e, store))
            }
        }
    }

    /// [`Rdy::from_store`] past the held-batch setup.
    fn over_store(project: &Path, mut store: Store, context: Context) -> Rdy {
        let Context {
            pack,
            rules,
            lineage,
            fingerprint,
            config: cfg,
        } = context;
        // trk1: the freeze checks and every content hash use the pack's tracking fields
        store.set_tracking(pack.tracking());
        let areas = Arc::new(pack.area_matcher());
        let pack = Arc::new(pack);
        let EpochCaches {
            as_of,
            vpos,
            proposal_touched,
            canon_step_cache,
        } = EpochCaches::new();
        let (name, description) = site_identity(project, &cfg);
        let require_up_to_date = cfg.require_up_to_date();
        let idle_days = cfg.idle_days();
        let coverage_target = cfg.coverage_target();
        let coverage_gate = cfg.coverage_gate();
        let (propose_cadence, propose_changes) = (cfg.propose_cadence(), cfg.propose_changes());
        let decisions_home = cfg.decisions_home();
        let site_base_path = cfg.site.base_path.clone();
        let lease_ttl_ms = i64::from(cfg.lease_ttl_minutes()) * 60_000;
        let (seq, features) = crate::read_state::log_end_features(&store);
        // a placeholder until the first publish below, which replaces all of it
        let state = ArcSwap::from_pointee(ReadState {
            seq,
            features,
            check_records: crate::read_state::check_records(&store),
            canon_head: None,
            canon: Arc::new(Entry::new(None, None, None, Arc::new(vec![]))),
            views: imbl::HashMap::new(),
            tags: Arc::new(vec![]),
            pack: Arc::clone(&pack),
            areas: Arc::clone(&areas),
            rules: crate::read_state::StateRules::Loaded(Arc::clone(&rules)),
            root: Arc::from(project),
            reads_files: true,
            explicit_base: false,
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
            reader: store.reader(),
            as_of: Arc::clone(&as_of),
            vpos: Arc::clone(&vpos),
            proposal_touched: Arc::clone(&proposal_touched),
            canon_step_cache: Arc::clone(&canon_step_cache),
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
            lease_ttl_ms,
            coverage_memo: Default::default(),
            memo: Default::default(),
            history: Arc::new(crate::partial_history::HistoryCell::default()),
            detectors: &tensions::DETECTORS,
            error: None,
        });
        let mut r = Rdy {
            root: project.to_path_buf(),
            state,
            logged: None,
            as_of,
            vpos,
            proposal_touched,
            canon_step_cache,
            events: Events::new(),
            last_emitted: store.log_end(),
            emit_error: None,
            store,
            pack,
            areas,
            rules,
            lineage,
            fingerprint,
            serve: cfg.serve.resolve(),
            config: Arc::new(cfg),
            briefs: Arc::new(brief::BriefRegistry::new(brief::BRIEF_REGISTRY_CAP)),
            leases: Arc::new(crate::semantic::lease::LeaseRegistry::new()),
            detectors: &tensions::DETECTORS,
            recheck: None,
            commit_seed: None,
            transition_error: None,
            full_publish_panics: 0,
            baseline_pack: Mutex::new(None),
            instruction_env: Default::default(),
        };
        r.invalidate();
        r
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn pack(&self) -> &Pack {
        &self.pack
    }
    /// The loaded pack's compiled rules: the handle every state published under it shares.
    pub fn compiled_rules(&self) -> Arc<crate::check::rules::CompiledRules> {
        Arc::clone(&self.rules)
    }
    /// The `serve:` settings the config had when it was last loaded.
    pub fn serve_config(&self) -> ServeConfig {
        self.serve
    }

    /// The project's briefing registry: the same one for as long as this `Rdy` is open.
    pub fn briefs(&self) -> Arc<brief::BriefRegistry> {
        Arc::clone(&self.briefs)
    }

    /// The project's lease registry for review requests: the same one for as long as this `Rdy`
    /// is open.
    pub fn leases(&self) -> Arc<crate::semantic::lease::LeaseRegistry> {
        Arc::clone(&self.leases)
    }

    /// What the last `Store::open` did (a clone of the store's report).
    pub fn open_report(&self) -> OpenReport {
        self.store.open_report().clone()
    }

    /// The pack files as they were when the loaded pack was read: at open and after each
    /// successful reload.
    pub fn pack_fingerprint(&self) -> &PackFingerprint {
        &self.fingerprint
    }

    pub fn store(&self) -> &Store {
        &self.store
    }
    /// The store, to write to it directly. A raw write through store_mut() joins the open
    /// batch; the next publish or seal_open seals it.
    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// Makes the store's index durable up to everything written so far (see `Store::checkpoint`).
    /// An open batch is sealed first.
    pub fn checkpoint(&mut self) -> Result<(), RdyError> {
        self.seal_open()?;
        Ok(self.store.checkpoint()?)
    }

    /// Closes the project's store cleanly (see `Store::close`) and returns a failed checkpoint's
    /// error. An open batch is sealed first, with its moves. Dropping an `Rdy` closes it too,
    /// but can only report a failure on stderr.
    pub fn close(mut self) -> Result<(), RdyError> {
        let sealed = self.seal_open();
        let Rdy {
            state,
            logged,
            store,
            ..
        } = self;
        drop(logged);
        drop(state);
        let closed = store.close();
        sealed?;
        Ok(closed?)
    }

    /// Checkpoints if writes are waiting and the store has been idle long enough; true if it did.
    pub fn checkpoint_if_idle(&mut self) -> Result<bool, RdyError> {
        Ok(self.store.checkpoint_if_idle(std::time::Instant::now())?)
    }

    /// QA only: who holds this project's memory at its published state
    /// ([`crate::tensions::set::census`]). `held` are states a reader still holds; `live` reads
    /// the allocator's live bytes. Reads only: nothing is built, cleared or reopened.
    #[cfg(feature = "qa-memory-census")]
    pub fn memory_census(
        &self,
        held: &[Arc<ReadState>],
        live: &dyn Fn() -> Option<u64>,
    ) -> crate::tensions::set::census::MemoryCensus {
        crate::tensions::set::census::take(self, held, live, None)
    }

    /// QA only: [`Rdy::memory_census`] with every allocation it calls measured, for a control to
    /// check each against the allocator.
    #[cfg(feature = "qa-memory-census")]
    #[doc(hidden)]
    pub fn memory_census_units(
        &self,
    ) -> (
        crate::tensions::set::census::MemoryCensus,
        Vec<crate::tensions::set::census::MeasuredUnit>,
    ) {
        let mut units = vec![];
        let census = crate::tensions::set::census::take(self, &[], &|| None, Some(&mut units));
        (census, units)
    }

    /// The current published state: what every read reads. Cheap; a held state never changes.
    pub fn read(&self) -> Arc<ReadState> {
        self.state.load_full()
    }

    /// The caches the writer shares with the states it publishes in the current epoch.
    pub(crate) fn epoch_caches(&self) -> EpochCaches {
        EpochCaches {
            as_of: Arc::clone(&self.as_of),
            vpos: Arc::clone(&self.vpos),
            proposal_touched: Arc::clone(&self.proposal_touched),
            canon_step_cache: Arc::clone(&self.canon_step_cache),
        }
    }

    /// Starts a new, empty set of shared caches: after a content removal (or its failure past
    /// authorization) no state of the new epoch reuses an entry built from the old one.
    pub(crate) fn renew_epoch_caches(&mut self) {
        let EpochCaches {
            as_of,
            vpos,
            proposal_touched,
            canon_step_cache,
        } = EpochCaches::new();
        self.as_of = as_of;
        self.vpos = vpos;
        self.proposal_touched = proposal_touched;
        self.canon_step_cache = canon_step_cache;
    }

    /// Test hook: every state published from now on runs `d` in place of the registry's
    /// detectors. Republishes everything (`Delta::Full`); a failed publish leaves its error in
    /// the published state.
    #[doc(hidden)]
    pub fn set_detectors_for_tests(&mut self, d: &'static [&'static dyn tensions::Detector]) {
        self.detectors = d;
        let _ = self.publish(crate::Delta::Full);
    }

    /// Test hook: the next `n` `Delta::Full` publishes (a pack reload's, `invalidate`'s) panic
    /// before they change anything.
    #[doc(hidden)]
    pub fn panic_full_publishes_for_tests(&mut self, n: u32) {
        self.full_publish_panics = n;
    }

    /// Days without a write after which an open view is idle (`views.idle_days`, default 14).
    pub fn idle_days(&self) -> u32 {
        self.read().idle_days()
    }
}

/// The start lock that an outer project entry point (open, init, create a holder, open a
/// follower) takes and keeps until it ends; everything it calls borrows it. An init and a holder's
/// creation make the lock file when it is missing ([`enter`]) and remove the run objects they made
/// as they end, while the lock is still held, as a load does: a taker that opened the file before
/// finds that it left its name. An open makes none ([`enter_open`]).
pub(crate) struct ProjectEntry {
    start: Option<StartGuard>,
    new_run: Option<PathBuf>,
    new_file: Option<PathBuf>,
}

impl ProjectEntry {
    /// The guard to borrow, when the project's run directory allows one.
    pub(crate) fn guard(&self) -> Option<&StartGuard> {
        self.start.as_ref()
    }

    /// Takes the start lock of the project at `project` if its file stands and this entry holds
    /// none; makes nothing. Another holder is `E_LOCKED`, in the store's words. With no lock file,
    /// or one that cannot be opened, there is no guard.
    pub(crate) fn look(&mut self, project: &Path) -> Result<(), RdyError> {
        if self.start.is_some() {
            return Ok(());
        }
        let dot = project.join(".rdy");
        match StartGuard::try_take_existing(&dot) {
            Ok(ExistingLock::Held(start)) => self.start = Some(start),
            Ok(ExistingLock::Busy) => {
                return Err(StoreError::Locked(dot.join(layout::STORE_DIR)).into());
            }
            Ok(ExistingLock::Absent) | Err(_) => {}
        }
        Ok(())
    }
}

impl Drop for ProjectEntry {
    fn drop(&mut self) {
        if let Some(file) = &self.new_file {
            let _ = std::fs::remove_file(file);
        }
        if let Some(run) = &self.new_run {
            // the transition baseline record a batch under this entry kept is run state too
            crate::transition_cache::remove_record_in(run);
            let _ = std::fs::remove_dir(run);
        }
    }
}

/// The entry of an open ([`Rdy::open`], a holder's, a follower's): [`ProjectEntry::look`], so it
/// makes nothing in the project, which a failed load may be taking back. The open looks once more
/// when its store is open, for a start or a load that made the lock file meanwhile: a single try
/// with the store lock held, against the usual order, so it can only refuse.
pub(crate) fn enter_open(project: &Path) -> Result<ProjectEntry, RdyError> {
    race_point(RacePoint::Entering);
    let mut entry = ProjectEntry {
        start: None,
        new_run: None,
        new_file: None,
    };
    entry.look(project)?;
    race_point(RacePoint::Looked);
    Ok(entry)
}

/// Takes the start lock of the project at `project` once, for an init or a holder's creation,
/// making its run objects when they are missing. Another
/// holder (a start, a load, a claimed handoff) is `E_LOCKED`, in the store's words. The run
/// directory and lock file are made when missing. A run directory that cannot be made (a
/// read-only project, where no start or load can happen either) leaves the entry to the lock
/// file when one stands, else to the store's own lock.
pub(crate) fn enter(project: &Path) -> Result<ProjectEntry, RdyError> {
    let dot = project.join(".rdy");
    let run = dot.join(layout::RUN_DIR);
    let file = run.join(layout::START_LOCK_FILE);
    let new_run = std::fs::symlink_metadata(&run)
        .is_err()
        .then(|| run.clone());
    let new_file = std::fs::symlink_metadata(&file)
        .is_err()
        .then(|| file.clone());
    let mut entry = ProjectEntry {
        start: None,
        new_run,
        new_file,
    };
    match StartGuard::try_take(&dot) {
        Ok(Some(start)) => {
            entry.start = Some(start);
            Ok(entry)
        }
        Ok(None) => Err(StoreError::Locked(dot.join(layout::STORE_DIR)).into()),
        Err(_) => {
            // nothing of ours stands: the entry removes only what it made
            match StartGuard::try_take_existing(&dot) {
                Ok(ExistingLock::Held(start)) => {
                    entry.new_run = None;
                    entry.new_file = None;
                    entry.start = Some(start);
                    Ok(entry)
                }
                Ok(ExistingLock::Busy) => {
                    Err(StoreError::Locked(dot.join(layout::STORE_DIR)).into())
                }
                Ok(ExistingLock::Absent) | Err(_) => Ok(entry),
            }
        }
    }
}

/// The root lock (D-BHHAH) of the project at `project`, for a writer that does not open its store
/// through [`Rdy::open_store`] (an init before it makes anything, an upgrade): another holder,
/// whatever `.rdy` stands there, is `E_LOCKED`, and nothing is made.
pub(crate) fn take_root_lock(project: &Path) -> Result<rdy_store::root_lock::RootLock, RdyError> {
    match rdy_store::root_lock::RootLock::try_take(&rdy_store::root_lock::canonical_root(project)) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => Err(StoreError::Locked(project.join(".rdy").join(layout::STORE_DIR)).into()),
        Err(e) => Err(io(e)),
    }
}

/// `E_LOCKED` unless `start` is the start lock of the project at `project`.
pub(crate) fn check_start(project: &Path, start: &StartGuard) -> Result<(), RdyError> {
    if start.guards(&project.join(".rdy")) {
        return Ok(());
    }
    Err(RdyError::new(
        crate::E_LOCKED,
        format!(
            "the start lock this call holds is not the start lock of {}",
            project.display()
        ),
        "take the start lock of this project",
    ))
}

/// Test hook: while the guard is held, this thread knows a read-only store feature that the
/// next blob a project writes activates. Once it drops, no rdy knows the feature, so that
/// project's store is read-only (D-WWAK7). No CLI, MCP, config or environment path reaches it.
#[doc(hidden)]
pub fn read_only_feature_for_tests() -> rdy_store::format::TestFeature {
    rdy_store::format::inject_test_feature(
        rdy_store::format::FeatureClass::ReadOnlyCompatible,
        rdy_store::kinds::BLOB_CHUNK,
    )
}

/// A point of the race between an open and a failed load where a test hook runs
/// ([`with_race_hook_for_tests`]).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RacePoint {
    /// An open has not looked at the start lock file yet.
    Entering,
    /// An open has looked at the start lock file and found no holder; its store is not open yet.
    Looked,
    /// A failed load has removed the run objects it made, and not yet its directories.
    RunRemoved,
}

type RaceHook = Box<dyn FnMut(RacePoint)>;

thread_local! {
    /// This thread's race hook ([`with_race_hook_for_tests`]).
    static RACE_HOOK: RefCell<Option<RaceHook>> = const { RefCell::new(None) };
}

/// Test hook: runs `f` with `hook` called at each [`RacePoint`] on this thread. No CLI, MCP,
/// config or environment path reaches it.
#[doc(hidden)]
pub fn with_race_hook_for_tests<T>(
    hook: impl FnMut(RacePoint) + 'static,
    f: impl FnOnce() -> T,
) -> T {
    struct Off;
    impl Drop for Off {
        fn drop(&mut self) {
            RACE_HOOK.with(|h| *h.borrow_mut() = None);
        }
    }
    RACE_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    let _off = Off;
    f()
}

/// Calls this thread's race hook, if any, at `point`.
pub(crate) fn race_point(point: RacePoint) {
    let Some(mut hook) = RACE_HOOK.with(|h| h.borrow_mut().take()) else {
        return;
    };
    hook(point);
    RACE_HOOK.with(|h| *h.borrow_mut() = Some(hook));
}

/// A point of [`Rdy::complete_upgrade`] where a test hook runs
/// ([`with_completion_hook_for_tests`]).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionPhase {
    /// The receipt is read; the full fsck has not run.
    BeforeFsck,
    /// The full fsck passed; `FORMAT` is not published yet.
    Checked,
    /// `FORMAT` is published.
    Published,
}

type CompletionHook = Box<dyn FnMut(CompletionPhase) -> Result<(), RdyError>>;

thread_local! {
    /// This thread's completion hook ([`with_completion_hook_for_tests`]).
    static COMPLETION_HOOK: RefCell<Option<CompletionHook>> = const { RefCell::new(None) };
}

/// Test hook: runs `f` with `hook` called at each [`CompletionPhase`] of an upgrade completion
/// on this thread. An error the hook returns fails the completion there, as a kill or an I/O
/// error at that point would. No CLI, MCP, config or environment path reaches it.
#[doc(hidden)]
pub fn with_completion_hook_for_tests<T>(
    hook: impl FnMut(CompletionPhase) -> Result<(), RdyError> + 'static,
    f: impl FnOnce() -> T,
) -> T {
    struct Off;
    impl Drop for Off {
        fn drop(&mut self) {
            COMPLETION_HOOK.with(|h| *h.borrow_mut() = None);
        }
    }
    COMPLETION_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    let _off = Off;
    f()
}

/// Calls this thread's completion hook, if any, at `phase`.
fn completion_point(phase: CompletionPhase) -> Result<(), RdyError> {
    let Some(mut hook) = COMPLETION_HOOK.with(|h| h.borrow_mut().take()) else {
        return Ok(());
    };
    let r = hook(phase);
    COMPLETION_HOOK.with(|h| *h.borrow_mut() = Some(hook));
    r
}
