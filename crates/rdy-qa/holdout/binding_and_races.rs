//! Holdout Families 4 and 5: store binding and concurrent file edits. A checked plan commits only
//! on the store it was checked on, and a file that a person's editor saves while rdy rewrites it
//! keeps that save, or rdy says it left the file alone.
//!
//! The binding scenario runs every move by both routes to a write, each on fresh holders, in an
//! order drawn from its seed. The two race scenarios are real races with no hook in the product: a thread
//! saves the file as an editor does while rdy rewrites it, for a drawn number of rounds, never
//! fewer than [`ROUNDS`]. A lost save fails the scenario. A run that loses none says "not
//! reproduced" with its round count. The seed replays a run's draws, never its timing. Each
//! scenario ends with every round that broke the invariant.

use rdy_daemon::hooks::LocalHooks;
use rdy_engine::hooks::{FileResult, Harness, HookHost, HookTarget, RunContext};
use rdy_engine::{Rdy, W_HOOK_CONFLICT};
use rdy_model::{
    Assurance, Block, BlockId, Change, ChangeLinks, Hash, LandingRecord, Op, Proposal, Provenance,
    RepoId, Role, StateSnapshot, Tag,
};
use rdy_qa::fixtures::{output_within, rdy_command};
use rdy_qa::holdout::{self, Rng};
use rdy_store::hub_canon::{CanonMove, Moved};
use rdy_store::{Store, codec, kinds};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The fewest rounds of a race, and how many more a seed may draw.
const ROUNDS: usize = 1000;
const MORE_ROUNDS: usize = 501;

/// A hang guard on one child process, far past the work it covers.
const HANG: Duration = Duration::from_secs(120);

/// The most broken rounds a failure names; its first line counts them all.
const SHOWN: usize = 12;

/// `items` in a drawn order.
fn shuffled<T: Copy>(rng: &mut Rng, items: &[T]) -> Vec<T> {
    let mut left = items.to_vec();
    let mut drawn = Vec::with_capacity(left.len());
    while !left.is_empty() {
        drawn.push(left.swap_remove(rng.below(left.len())));
    }
    drawn
}

/// Writes `line` to stderr by a direct write, which libtest does not drop when a test passes.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

// ---------------------------------------------------------------------------------------------
// Family 4: a checked move is bound to its holder
// ---------------------------------------------------------------------------------------------

/// The writer's clock of every move (injected).
const AT: i64 = 1_700_000_000_000;

type Records = Vec<(u8, Vec<u8>)>;

fn prov(at: i64) -> Provenance {
    Provenance {
        actor: "human:a".into(),
        run: None,
        role: Role::Approver,
        at_ms: at,
    }
}

/// A block `id` whose body is `len` times `letter`.
fn block(id: &str, letter: char, len: usize) -> Block {
    Block {
        id: BlockId::parse(id).expect("a block id"),
        block_type: "claim".into(),
        parent: None,
        order: "a".into(),
        fields: BTreeMap::new(),
        body: std::iter::repeat_n(letter, len).collect(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn new_holder(dir: &Path) -> Store {
    Store::create_holder(dir, RepoId([7; 16])).expect("create a holder")
}

/// A scratch holder whose writes are pushed: each landing's new frames are one move batch.
struct Source {
    s: Store,
    /// The blocks of each landing's state.
    states: BTreeMap<Hash, Vec<Block>>,
}

impl Source {
    fn new(dir: &Path) -> Source {
        Source {
            s: new_holder(dir),
            states: BTreeMap::new(),
        }
    }

    /// Lands one change that creates `created` on `prev`, tagged `tag`. Returns the landing and
    /// the frames the writes added, in log order: what a push of it brings.
    fn land(&mut self, prev: Option<Hash>, created: &[Block], tag: &str) -> (Hash, Records) {
        let from = self.s.log_end();
        let s = &mut self.s;
        for b in created {
            s.put(kinds::BLOCK, b).expect("put a block");
        }
        let deps = prev
            .map(|p| s.reader().landing(&p).expect("the parent").changes)
            .unwrap_or_default();
        let change = Change {
            view: "work".into(),
            ops: created
                .iter()
                .map(|b| Op::Create { block: b.clone() })
                .collect(),
            deps,
            provenance: prov(1),
            justification: None,
            message: tag.into(),
            links: ChangeLinks::default(),
            read_identity: None,
        };
        let change = s.put(kinds::CHANGE, &change).expect("put the change");
        let mut blocks = prev.map(|p| self.states[&p].clone()).unwrap_or_default();
        blocks.extend_from_slice(created);
        let state = StateSnapshot {
            blocks: blocks
                .iter()
                .map(|b| (b.id.clone(), b.version_hash()))
                .collect(),
        };
        let state = s.put(kinds::SNAPSHOT, &state).expect("put the state");
        let proposal = Proposal {
            stable: None,
            prev: None,
            title: tag.into(),
            view: "work".into(),
            changes: vec![change],
            alternative: None,
            provenance: prov(2),
            canon_at: prev,
            summary: None,
        };
        let proposal = s.put(kinds::PROPOSAL, &proposal).expect("put the proposal");
        let record = LandingRecord {
            proposal,
            prev,
            state,
            approved_by: prov(3),
            changes: vec![change],
            chosen: None,
            checks: vec![],
            assurance: Assurance::Local,
            relayed_by: None,
            relay_evidence: None,
            approved_version: None,
            rebased_from: vec![],
            evidence: None,
            assessment: None,
            policy: None,
            read_identity: None,
        };
        let landing = s.put_landing_for_tests(&record).expect("put the landing");
        let tag = Tag {
            name: tag.into(),
            landing,
            message: None,
            tagged_by: prov(4),
        };
        s.put(kinds::TAG, &tag).expect("put the tag");
        self.states.insert(landing, blocks);
        let mut records = vec![];
        self.s
            .reader()
            .for_each_frame_from(from, self.s.log_end(), |_, raw, _, payload, _| {
                if rdy_store::sync_stream::is_sync_kind(codec::logical_kind(raw)) {
                    records.push((raw, payload.to_vec()));
                }
                Ok(())
            })
            .expect("read the new frames");
        (landing, records)
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Seed,
    Extend,
    Force,
    Hold,
}

/// How the batch checked on holder A reaches holder B.
#[derive(Clone, Copy, Debug)]
enum Route {
    /// `B.move_canon` of A's batch.
    Move,
    /// `B.apply_move` of the move that A prepared from its batch.
    Apply,
}

/// Moves `records` onto `s`, checked on `s` itself.
fn push(s: &mut Store, records: &Records, head: Hash, mv: CanonMove, expected: Option<Hash>) {
    let batch = s
        .reader()
        .check_move_batch(records.clone(), head)
        .expect("check a setup push");
    let moved = s
        .move_canon(&batch, &mv, expected, AT)
        .expect("move a setup push");
    assert_eq!(moved, Moved::Moved { tip: head });
}

/// What a move could change on `s`: its log end and every ref.
fn seen(s: &Store) -> impl PartialEq + std::fmt::Debug + use<> {
    (
        s.log_end(),
        s.reader().refs_with_prefix("").expect("the refs"),
    )
}

/// One round. Holders A and B take the same pushes, then each holds a sibling chain of its own:
/// the two differ only in the letters of one block's body and in the hold's tag, so their logs
/// end at the same place. The push under test builds on A's sibling block and leaves it out, as a
/// push leaves out what its holder has. So A can take it and B cannot: B's own check refuses it.
/// The batch checked on A must then be refused on B, which stays as it was. Returns how the round
/// broke that.
fn bound_round(kind: Kind, route: Route, len: usize, letters: [char; 2]) -> Result<(), String> {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let mut src = Source::new(&dir.path().join("source"));
    let (base, base_records) = src.land(None, &[block("b-00001", 'z', 8)], "base-1");
    // the parent of the sibling chains, and of the push under test
    let (sibling_on, push_on) = match kind {
        Kind::Seed => (None, None),
        Kind::Extend | Kind::Hold => (Some(base), Some(base)),
        Kind::Force => (Some(base), None),
    };
    let of_a = block("b-00002", letters[0], len);
    let of_b = block("b-00003", letters[1], len);
    let (ha, ha_records) = src.land(sibling_on, std::slice::from_ref(&of_a), "held-a");
    let (hb, hb_records) = src.land(sibling_on, std::slice::from_ref(&of_b), "held-b");
    let (head, mut records) =
        src.land(push_on, &[of_a.clone(), block("b-00004", 'y', 8)], "push-1");
    records.retain(|(_, payload)| Hash::of(payload) != of_a.version_hash());

    let mut a = new_holder(&dir.path().join("a"));
    let mut b = new_holder(&dir.path().join("b"));
    let canon = match kind {
        Kind::Seed => None,
        _ => Some(base),
    };
    for (s, sibling, sibling_records) in [(&mut a, ha, &ha_records), (&mut b, hb, &hb_records)] {
        if canon.is_some() {
            push(s, &base_records, base, CanonMove::Seed, None);
        }
        push(s, sibling_records, sibling, CanonMove::Hold, canon);
    }
    assert_eq!(a.log_end(), b.log_end(), "the holders end at one place");
    let (mv, expected) = match kind {
        Kind::Seed => (CanonMove::Seed, None),
        Kind::Extend => (CanonMove::Extend, canon),
        Kind::Force => (CanonMove::Force, canon),
        Kind::Hold => (CanonMove::Hold, canon),
    };
    let batch = a
        .reader()
        .check_move_batch(records.clone(), head)
        .expect("holder A takes the push");
    assert_eq!(batch.checked_at(), b.log_end(), "checked at B's position");
    let own = b.reader().check_move_batch(records.clone(), head);
    assert!(own.is_err(), "holder B's own check takes the push: {own:?}");
    b.check_holder().expect("holder B is sound before the move");
    let before = seen(&b);

    let on_b = match route {
        Route::Move => b.move_canon(&batch, &mv, expected, AT),
        Route::Apply => {
            let prepared = a
                .prepare_move(&batch, &mv, expected, AT)
                .expect("holder A prepares the move");
            b.apply_move(prepared)
        }
    };
    let mut broke = vec![];
    match on_b {
        Err(e) => say(&format!("  {kind:?} {route:?}: holder B refused: {e}")),
        Ok(moved) => broke.push(format!("holder B did not refuse the batch: {moved:?}")),
    }
    if seen(&b) != before {
        broke.push("holder B's log end or refs changed".into());
    }
    if let Err(e) = b.check_holder() {
        broke.push(format!("holder B's check then fails: {e}"));
    }
    // the batch is good where it was checked
    let moved = a.move_canon(&batch, &mv, expected, AT);
    match moved {
        Ok(Moved::Moved { tip }) if tip == head => {}
        other => broke.push(format!("holder A did not take its own batch: {other:?}")),
    }
    if let Err(e) = a.check_holder() {
        broke.push(format!("holder A's check fails after its move: {e}"));
    }
    if broke.is_empty() {
        Ok(())
    } else {
        Err(broke.join("; "))
    }
}

/// A move batch checked on one holder commits only there: on a second holder at an equal log
/// position it is refused and writes nothing, for every move and both ways a batch reaches a
/// write.
#[test]
fn hold_bind_a_checked_move_commits_only_on_its_holder() {
    const NAME: &str = "hold_bind_a_checked_move_commits_only_on_its_holder";
    let mut rng = holdout::scenario(NAME);
    let mut rounds = vec![];
    for kind in [Kind::Seed, Kind::Extend, Kind::Force, Kind::Hold] {
        for route in [Route::Move, Route::Apply] {
            rounds.push((kind, route));
        }
    }
    let mut broken = vec![];
    let rounds = shuffled(&mut rng, &rounds);
    for &(kind, route) in &rounds {
        let len = 1 + rng.below(4000);
        let letters = shuffled(&mut rng, &['a', 'b', 'c', 'd', 'e']);
        if let Err(e) = bound_round(kind, route, len, [letters[0], letters[1]]) {
            broken.push(format!("{kind:?} {route:?}, body of {len}: {e}"));
        }
    }
    assert!(
        broken.is_empty(),
        "{} of {} rounds broke the invariant:\n{}",
        broken.len(),
        rounds.len(),
        broken.join("\n")
    );
}

// ---------------------------------------------------------------------------------------------
// Family 5: an editor saves while rdy rewrites
// ---------------------------------------------------------------------------------------------

/// A person's editor on one file. Each save is atomic (a file beside it, renamed over it) and
/// numbered near the file's start. Before the next save, and at the end, the editor looks for its
/// last number there: rdy's rewrite of a file that holds a save keeps the number, so a file
/// without it lost the save.
struct Editor<'a> {
    file: &'a Path,
    beside: PathBuf,
    /// The bytes of save `n`.
    render: &'a (dyn Fn(u64) -> Vec<u8> + Sync),
    /// What stands before the number in a save.
    mark: &'static str,
    /// The number of the last save that landed; 0 before the first.
    saved: u64,
    lost: Option<String>,
}

impl<'a> Editor<'a> {
    fn new(
        file: &'a Path,
        mark: &'static str,
        render: &'a (dyn Fn(u64) -> Vec<u8> + Sync),
    ) -> Editor<'a> {
        let mut name = file.file_name().expect("a file name").to_os_string();
        name.push(".editor-swap");
        Editor {
            file,
            beside: file.with_file_name(name),
            render,
            mark,
            saved: 0,
            lost: None,
        }
    }

    /// Writes the next save beside the file; [`Editor::save`] puts it in place.
    fn stage(&self) {
        std::fs::write(&self.beside, (self.render)(self.saved + 1)).expect("write beside");
    }

    /// Looks for the last save, then renames the staged save over the file. A rename that the
    /// system refuses (a file held open, on some systems) saved nothing, as the editor sees.
    fn save(&mut self) {
        // a look that cannot read the file says nothing: a later one reads it
        let _ = self.look();
        if std::fs::rename(&self.beside, self.file).is_ok() {
            self.saved += 1;
        }
    }

    /// Records the last save as lost when the file is gone or no longer holds its number. An
    /// error is a file that could not be read (held open by another, on some systems).
    fn look(&mut self) -> std::io::Result<()> {
        if self.saved == 0 || self.lost.is_some() {
            return Ok(());
        }
        let found = match number_in(self.file, self.mark) {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if found != Some(self.saved) {
            self.lost = Some(format!(
                "save {} is gone: the file holds {}",
                self.saved,
                found.map_or("no save".into(), |n| format!("save {n}"))
            ));
        }
        Ok(())
    }
}

/// The number after `mark` in the first bytes of `file`; `None` with no number there.
fn number_in(file: &Path, mark: &str) -> std::io::Result<Option<u64>> {
    let mut head = Vec::new();
    File::open(file)?.take(1024).read_to_end(&mut head)?;
    let head = String::from_utf8_lossy(&head);
    Ok(head.split_once(mark).and_then(|(_, rest)| {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    }))
}

/// Waits `delay` without giving up the processor, or until `done`. It only moves a save about in
/// time; no result depends on how long it took.
fn spin(delay: Duration, done: &AtomicBool) {
    let from = Instant::now();
    while from.elapsed() < delay && !done.load(Ordering::SeqCst) {
        std::hint::spin_loop();
    }
}

/// Sets its flag when dropped, so a racer ends even when the work it races panics.
struct Ends<'a>(&'a AtomicBool);

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// How the editor saves in one round.
#[derive(Clone, Copy, Debug)]
enum Saves {
    /// Back to back until the call returns, with a pause between two.
    Loop { pause: Duration },
    /// Once, this long after the call starts. A save is lost only in the short span between the
    /// installer's last look at the file and its publication, and a loop of saves meets the
    /// installer's earlier looks instead.
    Once { after: Duration },
}

/// Runs `work` while `editor` saves as `saves` says. Returns what `work` gave.
fn race<T>(editor: &mut Editor<'_>, saves: Saves, work: impl FnOnce() -> T) -> T {
    let start = Barrier::new(2);
    let done = AtomicBool::new(false);
    editor.stage();
    let gave = std::thread::scope(|scope| {
        let (start, done, editor) = (&start, &done, &mut *editor);
        scope.spawn(move || {
            start.wait();
            match saves {
                Saves::Once { after } => {
                    spin(after, done);
                    editor.save();
                }
                Saves::Loop { pause } => loop {
                    editor.save();
                    if done.load(Ordering::SeqCst) {
                        break;
                    }
                    editor.stage();
                    spin(pause, done);
                },
            }
        });
        let _ends = Ends(done);
        start.wait();
        work()
    });
    editor.look().expect("read the file once the race ended");
    gave
}

/// Ends a race: with a lost save it fails with their count and the first of them, and with none it
/// says that the loss was not reproduced.
fn verdict(name: &str, rounds: usize, broken: &[String], tally: &str) {
    say(&format!("holdout {name}: {tally}"));
    assert!(
        broken.is_empty(),
        "a save was lost in {} of {rounds} rounds ({tally}); the first {}:\n{}",
        broken.len(),
        broken.len().min(SHOWN),
        broken[..broken.len().min(SHOWN)].join("\n")
    );
    say(&format!(
        "holdout {name}: not reproduced in {rounds} rounds"
    ));
}

/// What stands in the settings file when a round's call starts.
#[derive(Clone, Copy, Debug)]
enum Start {
    /// No file: the install creates it.
    Absent,
    /// A person's settings without rdy's entries: the install rewrites the file.
    Bare,
    /// A person's settings with rdy's entries: the remove rewrites the file.
    Hooked,
    /// Exactly what an install writes fresh: the remove deletes the file.
    Fresh,
}

const STARTS: [Start; 4] = [Start::Absent, Start::Bare, Start::Hooked, Start::Fresh];

/// The sizes of the person's own notes in the settings, in bytes: a larger file takes longer to
/// look at.
const NOTES: [usize; 3] = [0, 64 * 1024, 600 * 1024];

/// The number's key in the editor's settings. It sorts before every other key of them.
const SAVE_KEY: &str = "\"_editorSave\": ";

/// `settings` as the editor saves them: pretty JSON with the save's number first.
fn editor_bytes(rest: &str, n: u64) -> Vec<u8> {
    format!("{{\n  {SAVE_KEY}{n},\n{rest}\n").into_bytes()
}

/// While the rules hook installs and removes, an editor saves `.claude/settings.json`: every save
/// survives, whatever the installer reports.
#[test]
fn hold_race_hook_install_never_clobbers_an_editor_save() {
    const NAME: &str = "hold_race_hook_install_never_clobbers_an_editor_save";
    let mut rng = holdout::scenario(NAME);
    let rounds = ROUNDS + rng.below(MORE_ROUNDS);
    let dir = tempfile::tempdir().expect("a project directory");
    Rdy::init(dir.path(), "rdy-standard")
        .and_then(Rdy::close)
        .expect("init the project");
    let root = std::fs::canonicalize(dir.path()).expect("the project root");
    let host = LocalHooks::new(&root, std::env::current_exe().expect("this test binary"));
    let target = HookTarget::Rules {
        harness: Harness::ClaudeCode,
        worktree: None,
    };
    let folder = root.join(".claude");
    std::fs::create_dir_all(&folder).expect("the settings folder");
    let file = folder.join("settings.json");
    let fresh = host.fresh_rules_settings().expect("the fresh settings");
    let hooked: Value = serde_json::from_slice(&fresh).expect("the fresh settings are JSON");

    // per start and size, how long after a call starts a single save is aimed: it moves toward
    // the publication from what each round shows
    let mut aims = [[Duration::ZERO; NOTES.len()]; STARTS.len()];
    let mut broken = vec![];
    let (mut changed, mut conflicts, mut other, mut saves) = (0usize, 0usize, 0usize, 0u64);
    for round in 0..rounds {
        let at = rng.below(STARTS.len());
        let start = STARTS[at];
        let size = rng.below(NOTES.len());
        // what an install writes fresh holds no notes
        let size = if matches!(start, Start::Fresh) {
            0
        } else {
            size
        };
        let in_loop = rng.below(8) == 0;
        let pause = Duration::from_micros(*rng.pick(&[0, 100, 1000, 5000]));
        // -1.0 to 1.0, how far from the aim this round's single save goes
        let jitter = rng.below(2001) as f64 / 1000.0 - 1.0;

        let mut person = json!({
            "permissions": {"allow": ["Bash(ls:*)"]},
            "notes": "n".repeat(NOTES[size]),
        });
        if matches!(start, Start::Hooked) {
            person["hooks"] = hooked["hooks"].clone();
        }
        if matches!(start, Start::Fresh) {
            person = hooked.clone();
        }
        let pretty = serde_json::to_string_pretty(&person).expect("settings text");
        let rest = pretty.strip_prefix("{\n").expect("a settings object");
        let render = |n: u64| editor_bytes(rest, n);
        match start {
            Start::Absent => {
                let _ = std::fs::remove_file(&file);
            }
            Start::Fresh => std::fs::write(&file, &fresh).expect("the fresh file"),
            Start::Bare | Start::Hooked => {
                std::fs::write(&file, render(0)).expect("the person's file")
            }
        }

        let aim = aims[at][size];
        let spread = aim / 8 + Duration::from_micros(100);
        let after = if jitter < 0.0 {
            aim.saturating_sub(spread.mul_f64(-jitter))
        } else {
            aim + spread.mul_f64(jitter)
        };
        let plan = if in_loop {
            Saves::Loop { pause }
        } else {
            Saves::Once { after }
        };
        let remove = matches!(start, Start::Hooked | Start::Fresh);
        let mut editor = Editor::new(&file, SAVE_KEY, &render);
        let done = race(&mut editor, plan, || {
            let ctx = RunContext::new();
            if remove {
                host.remove(&target, &ctx)
            } else {
                host.install(&target, &ctx)
            }
        })
        .unwrap_or_else(|e| panic!("round {round}, {start:?}: the call failed: {e}"));
        saves += editor.saved;

        let conflict = done.warnings.iter().any(|w| w.code == W_HOOK_CONFLICT);
        let result = done.files.first().map(|f| f.result);
        match result {
            _ if conflict => conflicts += 1,
            Some(FileResult::Written | FileResult::Removed) => changed += 1,
            _ => other += 1,
        }
        if let Some(lost) = &editor.lost {
            broken.push(format!(
                "round {round}, {start:?} with {} bytes of notes, {plan:?}: the call gave \
                 {result:?}{}; {lost}",
                NOTES[size],
                if conflict { " with a conflict" } else { "" },
            ));
        } else if !in_loop {
            // a save that still stands as the editor wrote it came after the publication
            let late =
                !conflict && std::fs::read(&file).is_ok_and(|now| now == render(editor.saved));
            aims[at][size] = if late {
                aim - aim / 16
            } else {
                aim + aim / 16 + Duration::from_micros(20)
            };
        }
        let _ = std::fs::remove_file(&editor.beside);
    }
    assert!(
        changed > 0 && saves > 0,
        "the race never met: {changed} calls changed the file, {saves} saves"
    );
    verdict(
        NAME,
        rounds,
        &broken,
        &format!(
            "{rounds} rounds, {changed} calls changed the file, {conflicts} reported a conflict, \
             {other} did neither, {saves} editor saves"
        ),
    );
}

/// The number's mark in the editor's instruction file.
const LINE_MARK: &str = "editor save ";

/// While `rdy setup` writes the stub, an editor saves `AGENTS.md` in a loop: every save survives,
/// whatever the command reports.
#[test]
fn hold_race_setup_never_clobbers_agents_md() {
    const NAME: &str = "hold_race_setup_never_clobbers_agents_md";
    let mut rng = holdout::scenario(NAME);
    let rounds = ROUNDS + rng.below(MORE_ROUNDS);
    let dir = tempfile::tempdir().expect("a project directory");
    Rdy::init(dir.path(), "rdy-standard")
        .and_then(Rdy::close)
        .expect("init the project");
    let (agents, claude) = (dir.path().join("AGENTS.md"), dir.path().join("CLAUDE.md"));
    let setup = || {
        let mut cmd = rdy_command();
        cmd.arg("--project")
            .arg(dir.path())
            .arg("setup")
            .env_remove("RDY_ACTOR")
            .env_remove("RDY_RUN")
            .current_dir(dir.path());
        output_within(&mut cmd, HANG).unwrap_or_else(|e| panic!("{e}"))
    };
    // once with no race: it makes this home's rules project and writes both files
    let first = setup();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let stubbed = std::fs::read(&claude).expect("the stub in CLAUDE.md");

    let mut broken = vec![];
    let (mut succeeded, mut refused, mut saves) = (0usize, 0usize, 0u64);
    for round in 0..rounds {
        let text = "A person's own line.\n".repeat(1 + rng.below(200));
        // CLAUDE.md holds the stub already, or setup writes it first
        let claude_stubbed = rng.below(2) == 0;
        let pause = Duration::from_micros(*rng.pick(&[100, 500, 2000, 8000]));
        let render = |n: u64| format!("{LINE_MARK}{n}\n{text}").into_bytes();
        std::fs::write(&agents, render(0)).expect("the person's AGENTS.md");
        if claude_stubbed {
            std::fs::write(&claude, &stubbed).expect("a stubbed CLAUDE.md");
        } else {
            std::fs::write(&claude, &text).expect("a person's CLAUDE.md");
        }
        let mut editor = Editor::new(&agents, LINE_MARK, &render);
        let out = race(&mut editor, Saves::Loop { pause }, setup);
        saves += editor.saved;
        if out.status.success() {
            succeeded += 1;
        } else {
            refused += 1;
        }
        if let Some(lost) = &editor.lost {
            broken.push(format!(
                "round {round}, a pause of {pause:?}, CLAUDE.md stubbed {claude_stubbed}: setup \
                 exited {:?}; {lost}",
                out.status.code()
            ));
        }
        let _ = std::fs::remove_file(&editor.beside);
    }
    assert!(saves > 0, "the race never met: the editor saved nothing");
    verdict(
        NAME,
        rounds,
        &broken,
        &format!(
            "{rounds} rounds, setup succeeded in {succeeded} and refused in {refused}, {saves} \
             editor saves"
        ),
    );
}
