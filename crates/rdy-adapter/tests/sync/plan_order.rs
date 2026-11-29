//! A hub's seed move writes a push's records in the order of its batch files, and a push's
//! files may come in any order (`Snapshot::check_quarantine`). A holder's first batch can then
//! hold a PLAN before its predecessor, its seal's landing or its bound proposal. The holder
//! check reads a plan's links over its whole batch, as the take's receive check does, so such a
//! holder passes fsck and its `dedup_spans` upgrade.
use rdy_adapter::maintenance;
use rdy_adapter::stream::{ObjectKey, StreamPurpose};
use rdy_adapter::sync::{CanonMove, Moved};
use rdy_adapter::{Hash, RepoId, StoreHandle, StoreMode};
use rdy_engine::answer::AnswerRequest;
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::pending::{CARD_MAX_TOKENS, ItemKind, PendingQuery};
use rdy_engine::{Rdy, Session, WriteRequest};
use rdy_model::Role;
use rdy_store::format::{FEATURE_DEDUP_SPANS, FEATURE_SNAPSHOT_DELTA, read_format_file};
use rdy_store::redaction::StoredFrame;
use rdy_store::segment::Location;
use rdy_store::{OpenPolicy, Store, kinds};
use serde_json::json;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};

/// The writer's clock of every move (pinned on the calling thread).
const AT: i64 = 1_763_164_800_000;

fn session(role: Role) -> Session {
    Session::human("human:founder".into(), role).unwrap()
}

/// A project at `dir` with three landings of view `work`, each with its bound and sealed plan
/// (a chain of two). Returns its repo and the last landing.
fn source(dir: &Path) -> (RepoId, Hash) {
    source_with(dir, false)
}

/// [`source`], each later landing with a decision block too when `decisions` is set, so its
/// seal names a decision.
fn source_with(dir: &Path, decisions: bool) -> (RepoId, Hash) {
    source_of(dir, decisions, 4)
}

/// [`source_with`] with `landings` landings.
fn source_of(dir: &Path, decisions: bool, landings: usize) -> (RepoId, Hash) {
    std::fs::create_dir_all(dir).unwrap();
    drop(Rdy::init(dir, "rdy-standard").unwrap());
    let mut r = Rdy::open(dir).unwrap();
    let repo = r.store().reader().repo_id().unwrap().unwrap();
    let mut head = None;
    let mut doc: Option<String> = None;
    for i in 0..landings {
        // the first landing makes the doc; each later one adds a block to it, an exception the
        // approver confirms, so its plan is a chain of a bound version and a sealed one
        let ops = match &doc {
            None => json!([
                {"op": "create", "type": "doc", "id": "$d",
                 "fields": {"name": "guide", "title": "Guide", "doc_type": "page"}},
                {"op": "create", "type": "prose", "id": "$p", "parent": "$d",
                 "body": "The first step."}
            ]),
            Some(d) if decisions => json!([
                {"op": "create", "type": "prose", "id": "$p", "parent": d,
                 "body": format!("Step {i} of the chain.")},
                {"op": "create", "type": "decision", "id": "$x", "parent": d,
                 "fields": {"statement": format!("Take step {i}."), "status": "proposed"}}
            ]),
            Some(d) => json!([
                {"op": "create", "type": "prose", "id": "$p", "parent": d,
                 "body": format!("Step {i} of the chain.")}
            ]),
        };
        let w = r
            .write(
                &session(Role::Writer),
                WriteRequest {
                    view: "work".into(),
                    ops: serde_json::from_value(ops).unwrap(),
                    justification: None,
                    message: "plan order".into(),
                },
            )
            .unwrap();
        if doc.is_none() {
            doc = Some(w.created["$d"].clone());
        }
        let p = r
            .propose(&session(Role::Writer), "work", "work", Some("test summary"))
            .unwrap();
        confirm_exceptions(&mut r, &p);
        head = Some(
            r.land(&session(Role::Approver), &p.id)
                .unwrap()
                .parse()
                .unwrap(),
        );
    }
    r.close().unwrap();
    (repo, head.unwrap())
}

/// Confirms each exception beside version `p`, as the person answering for themselves: each
/// answer is a new version of the view's plan.
fn confirm_exceptions(r: &mut Rdy, p: &rdy_engine::ProposalInfo) {
    let s = session(Role::Approver);
    let q = r
        .read()
        .pending(&PendingQuery {
            person: s.actor.clone(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap();
    let refs: Vec<String> = q
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::Confirm && i.batch.as_deref() == Some(p.r#ref.as_str()))
        .map(|i| i.r#ref.clone())
        .collect();
    for item in refs {
        r.answer(
            &s,
            &s.actor,
            AnswerRequest {
                r#ref: item.clone(),
                option: "confirm".into(),
                card_hash: None,
                note: None,
                relay: RelayInput::default(),
                brief: None,
            },
        )
        .unwrap_or_else(|e| panic!("confirm {item}: {e}"));
    }
}

/// The canon history of `head` in the project at `dir`, as named-key pages of at most `limit`
/// keys, each written to its own file under `out`; the files in reverse page order, as a hub
/// may hand them to its check.
fn reversed_pages(dir: &Path, head: Hash, limit: usize, out: &Path) -> Vec<PathBuf> {
    let mut paths = pages(dir, head, limit, out);
    paths.reverse();
    paths
}

/// The pages of [`reversed_pages`] in page order, as files under `out`.
fn pages(dir: &Path, head: Hash, limit: usize, out: &Path) -> Vec<PathBuf> {
    let h = StoreHandle::open(dir).unwrap();
    let s = h.snapshot().unwrap();
    let mut pages: Vec<Vec<ObjectKey>> = vec![];
    let mut after = None;
    loop {
        let page = s
            .history_page(StreamPurpose::CanonHistory, head, None, after, limit)
            .unwrap();
        pages.push(page.keys);
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    let mut paths = vec![];
    for (i, keys) in pages.iter().enumerate() {
        let mut bytes = Vec::new();
        s.write_history_keys(StreamPurpose::CanonHistory, head, keys, &mut bytes)
            .unwrap();
        let p = out.join(format!("page{i}.rdysync"));
        std::fs::write(&p, bytes).unwrap();
        paths.push(p);
    }
    drop(s);
    h.close().unwrap();
    paths
}

/// Seeds the holder `h` with the push `paths`, in that file order.
fn seed(h: &StoreHandle, paths: &[PathBuf], head: Hash) {
    let snap = h.snapshot().unwrap();
    let files: Vec<File> = paths.iter().map(|p| File::open(p).unwrap()).collect();
    let q = snap.check_quarantine(&files).unwrap();
    assert_eq!(
        h.move_canon(&q, CanonMove::Seed, None).unwrap(),
        Moved::Moved { tip: head }
    );
}

fn store_dir(root: &Path) -> PathBuf {
    root.join(".rdy").join("store")
}

/// The PLAN records of the holder at `root` in log order, each with its predecessor.
fn plans(root: &Path) -> Vec<(Hash, Option<Hash>)> {
    let s = Store::open_with_policy(&store_dir(root), OpenPolicy::RequireCurrent).unwrap();
    let mut out = vec![];
    s.reader()
        .for_each_record_from(
            Location {
                segment: 0,
                offset: 0,
            },
            s.log_end(),
            |_, f, _| {
                if let StoredFrame::Present { kind, payload, .. } = f
                    && rdy_store::codec::logical_kind(kind) == kinds::PLAN
                {
                    let (p, _) = rdy_store::plan_record::decode(kind, payload).unwrap();
                    out.push((Hash::of(payload), p.prev()));
                }
                Ok(())
            },
        )
        .unwrap();
    out
}

/// How many PLAN records of the holder at `root` stand in its log before their predecessor
/// (the holder has one batch of records: the seed move's).
fn plans_before_prev(root: &Path) -> usize {
    let all = plans(root);
    let at: HashMap<Hash, usize> = all.iter().enumerate().map(|(i, (h, _))| (*h, i)).collect();
    all.iter()
        .enumerate()
        .filter(|(i, (_, prev))| prev.and_then(|p| at.get(&p)).is_some_and(|j| j > i))
        .count()
}

/// How many sealed PLAN records of the holder at `root` that name a decision stand in its log
/// before their seal's landing.
fn decision_seals_before_landing(root: &Path) -> usize {
    let s = Store::open_with_policy(&store_dir(root), OpenPolicy::RequireCurrent).unwrap();
    let mut landings: HashMap<Hash, usize> = HashMap::new();
    let mut seals: Vec<(usize, Hash)> = vec![];
    let mut n = 0;
    s.reader()
        .for_each_record_from(
            Location {
                segment: 0,
                offset: 0,
            },
            s.log_end(),
            |_, f, _| {
                if let StoredFrame::Present { kind, payload, .. } = f {
                    let k = rdy_store::codec::logical_kind(kind);
                    if k == kinds::LANDING {
                        landings.insert(Hash::of(payload), n);
                    } else if k == kinds::PLAN {
                        let (p, _) = rdy_store::plan_record::decode(kind, payload).unwrap();
                        if let Some(seal) = p.seal()
                            && !seal.decisions.is_empty()
                        {
                            seals.push((n, seal.landing));
                        }
                    }
                }
                n += 1;
                Ok(())
            },
        )
        .unwrap();
    seals
        .iter()
        .filter(|(i, l)| landings.get(l).is_some_and(|j| j > i))
        .count()
}

/// A seed move of a push whose files come in reverse page order writes a plan before its
/// predecessor in the holder's one batch; the holder check and the engine's fsck pass.
#[test]
fn a_moved_plan_before_its_prev_in_one_batch_passes_the_holder_check() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let (repo, head) = source(&dir.path().join("p"));
    let paths = reversed_pages(&dir.path().join("p"), head, 4, dir.path());
    let root = dir.path().join("hub");
    let h = StoreHandle::create_holder(&root, repo).unwrap();
    seed(&h, &paths, head);
    h.close().unwrap();
    assert!(
        plans_before_prev(&root) > 0,
        "the fixture writes a plan before its prev"
    );
    let s = Store::open_with_policy(&store_dir(&root), OpenPolicy::RequireCurrent).unwrap();
    s.check_holder().unwrap();
    drop(s);
    let h = StoreHandle::open_holder(&root).unwrap();
    h.fsck().unwrap();
    h.close().unwrap();
}

/// The same holder, written at the level before span maps (`snapshot_delta`, no
/// `dedup_spans`), takes its `dedup_spans` upgrade: the upgrade's holder check passes.
#[test]
fn a_moved_plan_before_its_prev_takes_the_dedup_spans_upgrade() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let (repo, head) = source(&dir.path().join("p"));
    let paths = reversed_pages(&dir.path().join("p"), head, 4, dir.path());
    let root = dir.path().join("hub");
    {
        let _legacy = rdy_store::format::legacy_writer_for_tests();
        StoreHandle::create_holder(&root, repo)
            .unwrap()
            .close()
            .unwrap();
    }
    // the level before span maps: the snapshot delta step alone
    let before = [rdy_store::upgrade::snapshot_delta_step()];
    maintenance::upgrade_with_registry_for_tests(&root, false, &before).unwrap();
    let h = StoreHandle::open_with_registry_for_tests(&root, StoreMode::Holder, &before).unwrap();
    seed(&h, &paths, head);
    h.close().unwrap();
    let features = read_format_file(&store_dir(&root)).unwrap().unwrap();
    assert!(features.has(FEATURE_SNAPSHOT_DELTA));
    assert!(!features.has(FEATURE_DEDUP_SPANS));
    assert!(
        plans_before_prev(&root) > 0,
        "the fixture writes a plan before its prev"
    );
    let report = maintenance::upgrade(&root, false).unwrap_or_else(|e| panic!("{e:#?}"));
    assert!(report.changed, "{report:?}");
    let features = read_format_file(&store_dir(&root)).unwrap().unwrap();
    assert!(features.has(FEATURE_DEDUP_SPANS));
    let h = StoreHandle::open_holder(&root).unwrap();
    h.fsck().unwrap();
    h.close().unwrap();
}

/// A move checks its plans over the push and the holder, in any order, as a take does: a plan
/// whose chain continues a sealed version is refused with the plan's own text, and nothing is
/// written.
#[test]
fn a_move_of_a_plan_that_breaks_its_chain_is_refused() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("p");
    let (repo, head) = source(&p);
    // the canon history's records, from the source store
    let keys = {
        let h = StoreHandle::open(&p).unwrap();
        let s = h.snapshot().unwrap();
        let page = s
            .history_page(StreamPurpose::CanonHistory, head, None, None, 100_000)
            .unwrap();
        drop(s);
        h.close().unwrap();
        page.keys
    };
    let src = Store::open_with_policy(&store_dir(&p), OpenPolicy::RequireCurrent).unwrap();
    let mut records: Vec<(u8, Vec<u8>)> = keys
        .iter()
        .map(|k| src.reader().get_kind_raw(k.kind, &k.hash).unwrap())
        .collect();
    // two sealed plans: a copy of the second whose chain continues the first, a sealed version
    let sealed: Vec<Hash> = keys
        .iter()
        .filter(|k| k.kind == kinds::PLAN)
        .map(|k| k.hash)
        .filter(|h| src.reader().plan(h).unwrap().seal.is_some())
        .collect();
    assert!(sealed.len() >= 2);
    let mut broken = src.reader().plan(&sealed[1]).unwrap();
    broken.prev = Some(sealed[0]);
    let item = rdy_store::codec::item_new(kinds::PLAN, &broken);
    let bad = Hash::of(&item.1);
    records.push(item);
    drop(src);

    let root = dir.path().join("hub");
    StoreHandle::create_holder(&root, repo)
        .unwrap()
        .close()
        .unwrap();
    let h = Store::open_with_policy(&store_dir(&root), OpenPolicy::RequireCurrent).unwrap();
    let before = h.log_end();
    let e = h
        .reader()
        .check_move_batch(records, head)
        .expect_err("the move refuses the broken plan");
    assert!(
        e.to_string()
            .contains(&format!("plan {bad}: invalid chain")),
        "{e}"
    );
    assert_eq!(h.log_end(), before, "nothing is written");
}

/// A seed move that writes a sealed plan naming a decision before its seal's landing indexes
/// the decision at the landing's position as a take does: the holder passes fsck, and a
/// reindex gives the same tables.
#[test]
fn a_moved_decision_seal_before_its_landing_passes_fsck_and_reindex() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let (repo, head) = source_with(&dir.path().join("p"), true);
    let paths = reversed_pages(&dir.path().join("p"), head, 4, dir.path());
    let root = dir.path().join("hub");
    let h = StoreHandle::create_holder(&root, repo).unwrap();
    seed(&h, &paths, head);
    h.close().unwrap();
    assert!(
        decision_seals_before_landing(&root) > 0,
        "the fixture writes a decision seal before its landing"
    );
    let s = Store::open_with_policy(&store_dir(&root), OpenPolicy::RequireCurrent).unwrap();
    s.check_holder()
        .unwrap_or_else(|e| panic!("holder check: {e}"));
    drop(s);
    let h = StoreHandle::open_holder(&root).unwrap();
    h.fsck().unwrap_or_else(|e| panic!("fsck: {e}"));
    h.close().unwrap();
    let mut s = Store::open_with_policy(&store_dir(&root), OpenPolicy::RequireCurrent).unwrap();
    s.reindex().unwrap();
    s.check_holder()
        .unwrap_or_else(|e| panic!("holder check after reindex: {e}"));
    drop(s);
    let h = StoreHandle::open_holder(&root).unwrap();
    h.fsck()
        .unwrap_or_else(|e| panic!("fsck after reindex: {e}"));
    h.close().unwrap();
}

/// The pages in reverse order: each page's seals wait for landings of the next file.
fn reversed(mut p: Vec<PathBuf>) -> Vec<PathBuf> {
    p.reverse();
    p
}

/// A holder seeded by a move, in the file order `order`, of a source with `landings` decision landings, its
/// log's frame count, and the most frames its reindex read while a frame waited, with commits
/// of 8 frames and a wait cap of `cap`; the reindex's error, if any.
fn reindexed(
    dir: &Path,
    landings: usize,
    cap: u64,
    order: fn(Vec<PathBuf>) -> Vec<PathBuf>,
) -> (u64, u64, Result<(), String>) {
    let (repo, head) = source_of(&dir.join("p"), true, landings);
    let paths = order(pages(&dir.join("p"), head, 4, dir));
    let root = dir.join("hub");
    let h = StoreHandle::create_holder(&root, repo).unwrap();
    seed(&h, &paths, head);
    h.close().unwrap();
    let mut s = Store::open_with_policy(&store_dir(&root), OpenPolicy::RequireCurrent).unwrap();
    let mut frames = 0u64;
    s.reader()
        .for_each_record_from(
            Location {
                segment: 0,
                offset: 0,
            },
            s.log_end(),
            |_, _, _| {
                frames += 1;
                Ok(())
            },
        )
        .unwrap();
    let before = s.index_dump_for_tests().unwrap();
    let segments = segment_bytes(&root);
    let done = {
        let _limits = rdy_store::replay_limits_for_tests(8, cap);
        let done = s.reindex().map_err(|e| e.to_string());
        (rdy_store::replay_counts_for_tests().0, done)
    };
    if done.1.is_err() {
        // a refused rebuild leaves the index, the log and the format as they were, and no temp
        assert_eq!(s.index_dump_for_tests().unwrap(), before);
        assert_eq!(segment_bytes(&root), segments);
        assert!(!store_dir(&root).join("index.redb.tmp").exists());
        drop(s);
        let s = Store::open_with_policy(&store_dir(&root), OpenPolicy::RequireCurrent).unwrap();
        assert_eq!(s.index_dump_for_tests().unwrap(), before);
        assert_eq!(segment_bytes(&root), segments);
        drop(s);
    } else {
        s.check_holder()
            .unwrap_or_else(|e| panic!("holder check after reindex: {e}"));
        drop(s);
        let h = StoreHandle::open_holder(&root).unwrap();
        h.fsck()
            .unwrap_or_else(|e| panic!("fsck after reindex: {e}"));
        h.close().unwrap();
    }
    (frames, done.0, done.1)
}

/// The bytes of the holder at `root`'s segments and FORMAT file, by name.
fn segment_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    let dir = store_dir(root);
    let mut out: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir.join("segments"))
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    out.sort();
    let format = rdy_store::format::FORMAT_FILE;
    out.push((format.into(), std::fs::read(dir.join(format)).unwrap()));
    out
}

/// A replay commits again as soon as no frame of its batch waits: once the object a moved
/// seal waits for comes, the rest of the batch commits every chunk (8 frames here), so no row
/// of it is held for the seal.
#[test]
fn a_replay_holds_its_commit_only_while_a_frame_waits() {
    let _clock = rdy_engine::pin_clock(AT);
    let d = tempfile::tempdir().unwrap();
    let (repo, head) = source_of(&d.path().join("p"), true, 8);
    let base = pages(&d.path().join("p"), head, 4, d.path());
    // the pages in order, with one page moved to the front: its seals wait for a landing of a
    // later file; the first such page from the end
    let mut tried = 0;
    for k in (1..base.len()).rev() {
        let mut p = base.clone();
        let moved = p.remove(k);
        p.insert(0, moved);
        let root = d.path().join(format!("hub{k}"));
        let h = StoreHandle::create_holder(&root, repo).unwrap();
        seed(&h, &p, head);
        h.close().unwrap();
        let mut s = Store::open_with_policy(&store_dir(&root), OpenPolicy::RequireCurrent).unwrap();
        let (peak, after, commits) = {
            let _limits = rdy_store::replay_limits_for_tests(8, u64::MAX);
            s.reindex().unwrap();
            rdy_store::replay_counts_for_tests()
        };
        tried += 1;
        if peak == 0 {
            continue;
        }
        assert!(after > 16, "frames after the wait: {after}");
        assert!(
            commits >= after / 8 - 1,
            "{commits} commits for the {after} frames after the wait"
        );
        s.check_holder().unwrap();
        drop(s);
        let h = StoreHandle::open_holder(&root).unwrap();
        h.fsck().unwrap();
        h.close().unwrap();
        return;
    }
    panic!("no moved page waits ({tried} tried)");
}

/// A record that waits for an object past the replay's wait cap fails the replay, which names
/// its batch; the index, the log and the format stay as they were, also after a reopen.
#[test]
fn a_replay_past_the_wait_cap_fails_and_names_the_batch() {
    let _clock = rdy_engine::pin_clock(AT);
    let dir = tempfile::tempdir().unwrap();
    let (_, peak, done) = reindexed(dir.path(), 12, 8, reversed);
    assert!(peak > 8, "{peak}");
    let e = done.expect_err("the replay refuses a wait past its cap");
    assert!(
        e.contains("the batch at segment ")
            && e.contains("waits for an object more than 8 frames later"),
        "{e}"
    );
    let h = StoreHandle::open_holder(&dir.path().join("hub")).unwrap();
    h.fsck().unwrap();
    h.close().unwrap();
}
