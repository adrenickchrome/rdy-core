//! The swarm's oracles (sg5): what the final state must hold, computed apart from the paths the
//! actors used. The reference tensions are a full rebuild after a reindex, in this process, not
//! the carry the agents saw; the collisions come from the journal and the included sets only,
//! never from a tension (Review Focus 2). Each oracle reads a copy of the project, with no daemon,
//! so a reopen that logs a batch never changes what another oracle reads.
use super::journal::{Entry, Outcome};
use crate::daemon::{exited, human_command, short_tempdir};
use crate::fixtures::output_within;
use rdy_engine::tensions::{TensionStatus, tension_label};
use rdy_engine::{EventKind, Rdy};
use rdy_store::segment::Location;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A command's hang guard, not a speed check.
const CLI_BUDGET: Duration = Duration::from_secs(120);

/// Copies the tree `from` to `to` (which must not exist): directories, files and links. A socket or another special file is left out: it means nothing without its process. An error keeps its kind and names the step and the path that failed.
pub fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to).map_err(failed("create directory", to))?;
    for entry in std::fs::read_dir(from).map_err(failed("list", from))? {
        let entry = entry.map_err(failed("list", from))?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry
            .file_type()
            .map_err(failed("read the type of", &src))?;
        if kind.is_dir() {
            copy_tree(&src, &dst)?;
        } else if kind.is_file() {
            // a live store holds a byte-range lock on some platforms that refuses a plain copy;
            // the seam reads the bytes the way a kill would leave them
            if std::fs::copy(&src, &dst).is_err() {
                let bytes = crate::platform::read_live_file(&src).map_err(failed("read", &src))?;
                std::fs::write(&dst, bytes).map_err(failed("write", &dst))?;
            }
        } else if kind.is_symlink() {
            crate::platform::copy_link(&src, &dst).map_err(failed("copy the link", &src))?;
        }
    }
    Ok(())
}

/// An error of [`copy_tree`]'s `step` at `path`, of the same kind.
fn failed<'a>(step: &'a str, path: &'a Path) -> impl FnOnce(std::io::Error) -> std::io::Error + 'a {
    move |e| std::io::Error::new(e.kind(), format!("{step} {}: {e}", path.display()))
}

/// The pid in the `daemon.pid` of the project at `dir`, if it parses and that process is alive
/// (the check of `Served::daemon_pid`).
fn running_daemon(dir: &Path) -> Option<u32> {
    let bytes = std::fs::read(rdy_daemon::RunDir::of_project(dir).pid_file()).ok()?;
    let pid = rdy_daemon::sys::parse_pid_record(&bytes)?.pid();
    (crate::platform::process_running(pid) && !exited(pid)).then_some(pid)
}

/// A copy of the project at `dir`, in a new short temporary directory: the guard that removes
/// it, and its path. Panics if the project's daemon still runs: it writes and renames files in
/// the background, so a copy could miss a file it had already listed.
pub fn copy_of(dir: &Path) -> (tempfile::TempDir, PathBuf) {
    if let Some(pid) = running_daemon(dir) {
        panic!(
            "cannot copy {}: its daemon, pid {pid}, still runs",
            dir.display()
        );
    }
    let keep = short_tempdir();
    let to = keep.path().join("p");
    copy_tree(dir, &to).unwrap_or_else(|e| panic!("cannot copy {}: {e}", dir.display()));
    (keep, to)
}

/// Opens a copy of `dir` in this process; `f` reads it; the copy is closed and removed.
fn on_copy<T>(dir: &Path, f: impl FnOnce(&mut Rdy) -> T) -> T {
    let (_keep, copy) = copy_of(dir);
    let mut r =
        Rdy::open(&copy).unwrap_or_else(|e| panic!("cannot open a copy of {}: {e}", dir.display()));
    let out = f(&mut r);
    r.close()
        .unwrap_or_else(|e| panic!("cannot close a copy of {}: {e}", dir.display()));
    out
}

/// The reference tensions of the project at `frozen`: in this process, on a copy with no
/// daemon, a reindex and then a full build of the tension set (`tensions_rebuilt`, not the
/// carry the agents saw); the open ones, label → kind. A read-time intent overlap is not in the
/// set.
pub fn reference(frozen: &Path) -> BTreeMap<String, String> {
    on_copy(frozen, |r| {
        r.reindex()
            .unwrap_or_else(|e| panic!("cannot reindex a copy of {}: {e}", frozen.display()));
        let st = r.read();
        let set = st
            .tensions_rebuilt()
            .unwrap_or_else(|e| panic!("cannot build the tensions of {}: {e}", frozen.display()));
        set.iter()
            .filter(|t| !t.read_time && st.tension_status(t) == TensionStatus::Open)
            .map(|t| (tension_label(&t.id), t.kind.name().to_string()))
            .collect()
    })
}

/// The tension moves the log of the project at `frozen` holds, from its start, in log order:
/// each `TensionOpened` and `TensionResolved` event of a replay, with its batch's location. Each
/// wraps the logged `TensionMove`, with its sides' actor, run and change.
pub fn logged_moves(frozen: &Path) -> Vec<(Location, EventKind)> {
    on_copy(frozen, |r| {
        let events = r
            .replay_events(Location {
                segment: 0,
                offset: 0,
            })
            .unwrap_or_else(|e| panic!("cannot replay the log of {}: {e}", frozen.display()));
        events
            .into_iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    EventKind::TensionOpened(_) | EventKind::TensionResolved(_)
                )
            })
            .map(|e| (e.seq, e.kind))
            .collect()
    })
}

/// The open views of the project at `frozen` that include each change, by change id: what is
/// still in flight there.
pub fn holders(frozen: &Path) -> BTreeMap<String, BTreeSet<String>> {
    on_copy(frozen, |r| {
        let st = r.read();
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for name in st.view_names() {
            if st.view_head(&name).is_none_or(|h| h.closed) {
                continue;
            }
            for c in st.included(&name).iter() {
                out.entry(c.to_string()).or_default().insert(name.clone());
            }
        }
        out
    })
}

/// One acknowledged `collide` write, as the collision oracle weighs it.
#[derive(Debug, Clone)]
pub struct Collide<'a> {
    pub actor: &'a str,
    pub change: &'a str,
    pub block: &'a str,
    /// The version the write named as its base.
    pub base: &'a str,
    pub view: &'a str,
    /// In every view that holds it, the change's chain on the block depends on a writer of the
    /// block other than the producer of `base`: the write (or a later one of its view) named the
    /// base of a conflict its view held and depends on every side, so it resolves the conflict
    /// (cres1) and is built on the other side, not on `base` alone.
    pub resolves: bool,
}

/// The pairs of `held` (sorted change ids) that are edit collisions: one block from one base, by
/// two different agents whose views were never members of one alternative set (`one_set`,
/// D-84QSN), neither of them a write that resolves a conflict.
pub fn collision_pairs(
    held: &[Collide<'_>],
    one_set: impl Fn(&str, &str) -> bool,
) -> BTreeSet<(String, String)> {
    let plain: Vec<&Collide<'_>> = held.iter().filter(|c| !c.resolves).collect();
    let mut out = BTreeSet::new();
    for (i, x) in plain.iter().enumerate() {
        for y in &plain[i + 1..] {
            if x.actor != y.actor
                && x.block == y.block
                && x.base == y.base
                && !one_set(x.view, y.view)
            {
                let (a, b) = if x.change < y.change {
                    (x.change, y.change)
                } else {
                    (y.change, x.change)
                };
                out.insert((a.to_string(), b.to_string()));
            }
        }
    }
    out
}

/// Whether change `c`'s chain on `block` in view `view` was built on another side: the chain is
/// `c` and the changes of the view that write the block and depend on it, directly or through
/// one another; it was built on another side when one of them depends on a change that writes the
/// block, is not in the chain and is not the producer of version `base` (a write that named a
/// conflict's base, or that the view made after it, resolves the conflict: cres1). The deps and
/// the ops are read from the stored changes, never from a tension.
fn resolved_in(st: &rdy_engine::ReadState, c: &str, block: &str, base: &str, view: &str) -> bool {
    let reader = st.reader();
    let parse = |h: &str| {
        h.parse::<rdy_model::Hash>()
            .unwrap_or_else(|e| panic!("{h} is not a hash: {e}"))
    };
    let read = |h: &rdy_model::Hash| {
        reader
            .change(h)
            .unwrap_or_else(|e| panic!("cannot read change {h}: {e}"))
    };
    let writes =
        |ch: &rdy_model::Change| ch.ops.iter().any(|op| op.block_id().to_string() == block);
    let root = reader
        .producer(&parse(base))
        .unwrap_or_else(|e| panic!("cannot read the producer of {base}: {e}"));
    // the view's changes that write the block, with their deps
    let writers: Vec<(rdy_model::Hash, Vec<rdy_model::Hash>)> = st
        .included(view)
        .iter()
        .map(|h| (*h, read(h)))
        .filter(|(_, ch)| writes(ch))
        .map(|(h, ch)| (h, ch.deps))
        .collect();
    let mut chain: BTreeSet<rdy_model::Hash> = BTreeSet::from([parse(c)]);
    loop {
        let before = chain.len();
        for (h, deps) in &writers {
            if deps.iter().any(|d| chain.contains(d)) {
                chain.insert(*h);
            }
        }
        if chain.len() == before {
            break;
        }
    }
    chain.iter().any(|m| {
        read(m)
            .deps
            .iter()
            .filter(|d| !chain.contains(*d) && Some(**d) != root)
            .any(|d| writes(&read(d)))
    })
}

/// The edit collisions the journal shows (D-84QSN): pairs of acknowledged `collide` changes on
/// one block from one base, by two different agents, whose two views were never members of one
/// alternative set (journal `alt_create` entries), and whose changes are both still in an open
/// view's included set in the project at `frozen`. A write whose chain on the block resolves a
/// conflict in every view that holds it (the write, or a later write of its view on the block,
/// depends on another writer of the block than the base's producer, cres1) collides with nobody.
/// Each pair is sorted. It reads only the journal, those included sets and the stored changes' deps and ops,
/// never a tension.
pub fn collisions(journal: &[Entry], frozen: &Path) -> BTreeSet<(String, String)> {
    let sets: Vec<BTreeSet<&str>> = journal
        .iter()
        .filter(|e| e.act == "alt_create" && e.outcome == Outcome::Ok)
        .map(|e| {
            e.view
                .iter()
                .chain(e.block.iter())
                .map(String::as_str)
                .collect()
        })
        .collect();
    let one_set = |a: &str, b: &str| sets.iter().any(|s| s.contains(a) && s.contains(b));
    let held = holders(frozen);
    let mut collides: Vec<Collide<'_>> = journal
        .iter()
        .filter(|e| e.act == "collide" && e.outcome == Outcome::Ok)
        .filter_map(|e| {
            Some(Collide {
                actor: &e.actor,
                change: e.change.as_deref()?,
                block: e.block.as_deref()?,
                base: e.base.as_deref()?,
                view: e.view.as_deref()?,
                resolves: false,
            })
        })
        .filter(|c| held.contains_key(c.change))
        .collect();
    // a change resolves when no view that holds it holds it on a chain built on the base alone
    on_copy(frozen, |r| {
        let st = r.read();
        for c in &mut collides {
            c.resolves = held[c.change]
                .iter()
                .all(|v| resolved_in(&st, c.change, c.block, c.base, v));
        }
    });
    collision_pairs(&collides, one_set)
}

/// The keys (kind, sorted blocks) of the open, blocking, all-canon tensions of an `rdy_tensions`
/// reply.
fn canon_blocking(reply: &Value) -> BTreeSet<(String, String)> {
    reply["tensions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["status"] == "open" && t["severity"] == "blocking")
        .filter(|t| {
            t["sides"].as_array().is_some_and(|s| {
                s.iter()
                    .all(|s| s["change"].is_null() && s["intent"].is_null())
            })
        })
        .map(|t| {
            let mut blocks: Vec<&str> = t["blocks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            blocks.sort_unstable();
            (
                t["kind"].as_str().unwrap_or("?").to_string(),
                blocks.join(", "),
            )
        })
        .collect()
}

/// The tensions a landing put into canon (ledger O2, the simulation form of invariant 6): those
/// open, blocking and all-canon in `after` and absent from `before`, keyed by kind and sorted
/// blocks. `before` and `after` are the relay's `rdy_tensions {scope: "canon", severity:
/// "blocking"}` replies around the landing. Each is `"{kind} on {blocks}"`.
pub fn new_blocking_canon(before: &Value, after: &Value) -> Vec<String> {
    let was = canon_blocking(before);
    canon_blocking(after)
        .difference(&was)
        .map(|(kind, blocks)| format!("{kind} on {blocks}"))
        .collect()
}

/// `rdy --json fsck` on a copy of the project at `dir`, in the command's own process (no
/// daemon), as the human `env` names: whether it succeeded, and its JSON.
pub fn fsck(dir: &Path, env: &[(String, String)]) -> (bool, Value) {
    let (_keep, copy) = copy_of(dir);
    let mut cmd = human_command(&copy, env, &["--json", "fsck"]);
    cmd.env("RDY_NO_DAEMON", "1");
    let out = output_within(&mut cmd, CLI_BUDGET).unwrap_or_else(|e| panic!("rdy fsck hung: {e}"));
    let ok = out.status.success();
    let text = String::from_utf8_lossy(if ok { &out.stdout } else { &out.stderr }).into_owned();
    let v = serde_json::from_str(text.trim()).unwrap_or(Value::String(text));
    (ok, v)
}

/// The check records the project at `dir` stores (D-JQD5X), read at its end on a copy with no
/// daemon: the durable requests, the check verdicts, the accepted verdicts, the versions canon
/// landed, the holds of each version the journal proposed, and the rule fixture's state at every
/// landing. Labels and hashes are as the tools print them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredChecks {
    /// Each durable request by label (`rq-<64 hex>`): its check, its mode (`Author` or
    /// `Independent`) and its version subject, if any.
    pub requests: BTreeMap<String, (String, String, Option<String>)>,
    /// Each check verdict by review hash: its request's label, its verdict (`Pass`, `Concern`,
    /// `Fail`) and its actor.
    pub reviews: BTreeMap<String, (String, String, String)>,
    /// Each accepted verdict, by its option `accept_verdict:<review>:<version>`.
    pub accepted: BTreeSet<String>,
    /// The proposal versions canon's chain landed.
    pub landed: BTreeSet<String>,
    /// For each version examined (by hash), the reviews its accepted-verdict issues name.
    pub holds: BTreeMap<String, BTreeSet<String>>,
    /// Each rule fixture (a claim keyed `FIXTURE_KEY`) that canon held unchecked: `<landing or
    /// canon>: <claim>`.
    pub unchecked: Vec<String>,
}

/// The review a held-verdict issue names: `<check> verdict <review> is accepted as blocking for
/// <P-x@n>`.
fn held_review(message: &str) -> Option<String> {
    let rest = message.split_once(" verdict ")?.1;
    let (review, tail) = rest.split_once(' ')?;
    tail.starts_with("is accepted as blocking for ")
        .then(|| review.to_string())
}

/// The rule fixtures `m` holds unchecked.
fn unchecked_in(m: &rdy_engine::Materialized) -> Vec<String> {
    use super::project::FIXTURE_KEY;
    m.iter()
        .filter(|b| b.block_type == "claim" && b.field_str("key") == Some(FIXTURE_KEY))
        .filter(|b| b.fields.get("checked") != Some(&rdy_model::FieldValue::Bool(true)))
        .map(|b| b.id.to_string())
        .collect()
}

/// `StoredChecks` of the open project `r`. `versions` names the proposal versions to read holds
/// of (`P-x@n` or a hash); each accepted version is read too.
pub fn stored_checks_of(r: &Rdy, versions: &BTreeSet<String>) -> StoredChecks {
    use rdy_engine::check::verdicts::{accepted_verdict_issues, parse_accept_option};
    let st = r.read();
    let reader = st.reader();
    let end = st.seq();
    let mut out = StoredChecks::default();
    let fail = |what: &str, e: &dyn std::fmt::Display| -> ! { panic!("cannot read {what}: {e}") };
    reader
        .for_each_check_request(end, |h, q| {
            let version = q.subject.version.map(|v| v.to_string());
            out.requests.insert(
                rdy_engine::check::requests::durable_label(&h),
                (q.check.clone(), format!("{:?}", q.mode), version),
            );
            Ok(())
        })
        .unwrap_or_else(|e| fail("the check requests", &e));
    reader
        .for_each_check_review(end, |h, rv| {
            let rdy_model::ReviewSubject::Check { request } = rv.subject else {
                return Ok(());
            };
            out.reviews.insert(
                h.to_string(),
                (
                    rdy_engine::check::requests::durable_label(&request),
                    format!("{:?}", rv.verdict),
                    rv.provenance.actor.clone(),
                ),
            );
            Ok(())
        })
        .unwrap_or_else(|e| fail("the check reviews", &e));
    let mut examine: BTreeSet<String> = versions.clone();
    reader
        .for_each_verdict_answer(end, |_, a| {
            if let Some(option) = a.option.clone() {
                if let Some((_, v)) = parse_accept_option(&option) {
                    examine.insert(v.to_string());
                }
                out.accepted.insert(option);
            }
            Ok(())
        })
        .unwrap_or_else(|e| fail("the accepted verdicts", &e));
    let chain = reader
        .landings()
        .unwrap_or_else(|e| fail("canon's chain", &e));
    for (l, rec) in &chain {
        out.landed.insert(rec.proposal.to_string());
        if let Some(v) = rec.approved_version {
            out.landed.insert(v.to_string());
        }
        let m = st
            .materialized(&rdy_engine::Scope::At(*l))
            .unwrap_or_else(|e| fail("canon at a landing", &e));
        out.unchecked
            .extend(unchecked_in(&m).into_iter().map(|b| format!("{l}: {b}")));
    }
    for v in examine {
        let Ok(pref) = r.resolve_proposal(&v) else {
            continue;
        };
        let p = st
            .proposal_version(&pref.version)
            .unwrap_or_else(|e| fail("a proposal version", &e));
        let issues = accepted_verdict_issues(&st, &pref, &p)
            .unwrap_or_else(|e| fail("a version's holds", &e));
        out.holds.insert(
            pref.version.to_string(),
            issues
                .iter()
                .filter_map(|i| held_review(&i.message))
                .collect(),
        );
    }
    out
}

/// `stored_checks_of` on a copy of the project at `dir`, with no daemon.
pub fn stored_checks(dir: &Path, versions: &BTreeSet<String>) -> StoredChecks {
    on_copy(dir, |r| stored_checks_of(r, versions))
}

/// `stored_checks` of a copy of `dir` after a reindex: what the log alone rebuilds.
pub fn stored_checks_reindexed(dir: &Path, versions: &BTreeSet<String>) -> StoredChecks {
    on_copy(dir, |r| {
        r.reindex()
            .unwrap_or_else(|e| panic!("cannot reindex a copy of {}: {e}", dir.display()));
        stored_checks_of(r, versions)
    })
}

/// The proposal versions an `Ok` `propose` or `wc_propose` entry of `journal` names.
pub fn proposed_versions(journal: &[Entry]) -> BTreeSet<String> {
    journal
        .iter()
        .filter(|e| matches!(e.act, "propose" | "wc_propose") && e.outcome == Outcome::Ok)
        .filter_map(|e| e.block.clone())
        .collect()
}

/// The check oracle (D-JQD5X, D-ME2HD; system/quality-gate tb-A4DAV), read from the stored records
/// of the project at `dir` and compared with `journal`. Each violation is one line:
/// - a version held by a verdict no person accepted for it (an unaccepted verdict blocked a ready
///   version, or a new version inherited a hold);
/// - a version canon landed with a verdict a person accepted for it (its case still holds: the
///   swarm reads no code, so no case changes);
/// - an acknowledged acceptance the store does not hold, or a stored one no entry made;
/// - an acknowledged request or verdict the store does not hold (a kill lost it);
/// - a rule fixture canon held unchecked at a landing.
pub fn check_violations(journal: &[Entry], dir: &Path) -> Vec<String> {
    let stored = stored_checks(dir, &proposed_versions(journal));
    check_violations_of(journal, &stored)
}

/// `check_violations` on records already read.
pub fn check_violations_of(journal: &[Entry], stored: &StoredChecks) -> Vec<String> {
    let mut out = vec![];
    let accepted: BTreeSet<(String, String)> = stored
        .accepted
        .iter()
        .filter_map(|o| rdy_engine::check::verdicts::parse_accept_option(o))
        .map(|(r, v)| (r.to_string(), v.to_string()))
        .collect();
    for (v, reviews) in &stored.holds {
        for r in reviews {
            if !accepted.contains(&(r.clone(), v.clone())) {
                out.push(format!(
                    "version {v} is held by verdict {r}, which no person accepted for it"
                ));
            }
        }
    }
    for (r, v) in &accepted {
        if stored.landed.contains(v) {
            out.push(format!(
                "version {v} landed with verdict {r} accepted as blocking for it"
            ));
        }
    }
    let field = |e: &Entry, f: fn(&super::journal::CheckFacts) -> Option<String>| {
        e.check.as_ref().and_then(f)
    };
    let mut answered: BTreeSet<String> = BTreeSet::new();
    for e in journal.iter().filter(|e| e.act == "accept_check_verdict") {
        let Some(option) = field(e, |c| c.answer.clone()) else {
            continue;
        };
        answered.insert(option.clone());
        if e.outcome == Outcome::Ok && !stored.accepted.contains(&option) {
            out.push(format!("acknowledged acceptance {option} is not stored"));
        }
    }
    for option in &stored.accepted {
        if !answered.contains(option) {
            out.push(format!("stored acceptance {option} was never sent"));
        }
    }
    for e in journal.iter().filter(|e| e.outcome == Outcome::Ok) {
        match e.act {
            "check_run" | "check_request" => {
                if let Some(rq) = field(e, |c| c.request.clone())
                    && !stored.requests.contains_key(&rq)
                {
                    out.push(format!(
                        "acknowledged request {rq} ({} step {}) is not stored",
                        e.actor, e.step
                    ));
                }
            }
            "check_submit" => {
                if let Some(rv) = field(e, |c| c.review.clone())
                    && !stored.reviews.contains_key(&rv)
                {
                    out.push(format!(
                        "acknowledged verdict {rv} ({} step {}) is not stored",
                        e.actor, e.step
                    ));
                }
            }
            _ => {}
        }
    }
    for u in &stored.unchecked {
        out.push(format!("canon held the rule fixture unchecked at {u}"));
    }
    out
}

/// What the store must hold for the `ui_answer` entries of `journal` (D-6M0AF), read from `r`. Each
/// violation is one line:
/// - an acknowledged answer's landing the store does not hold, or one whose evidence is not the
///   form the page showed: the person's local card, its labels and choice, its hash, no relay;
/// - a refused answer's version in canon's chain;
/// - a version with two landings.
pub fn ui_violations_of(journal: &[Entry], r: &Rdy) -> Vec<String> {
    let st = r.read();
    let chain = st.reader().landings().expect("read canon's chain");
    let mut out = vec![];
    let version_of = |item: &str| match st.resolve_scope(&format!("proposal:{item}")) {
        Ok(rdy_engine::Scope::Proposal(h)) => Some(h),
        _ => None,
    };
    let mut landed = BTreeMap::new();
    for (_, rec) in &chain {
        *landed
            .entry(rec.approved_version.unwrap_or(rec.proposal))
            .or_insert(0usize) += 1;
    }
    for (v, n) in &landed {
        if *n > 1 {
            out.push(format!("version {} landed {n} times", v.short()));
        }
    }
    for e in journal.iter().filter(|e| e.act == "ui_answer") {
        let Some(ui) = &e.ui else { continue };
        let version = version_of(&ui.item);
        match (&e.outcome, &ui.landing) {
            (Outcome::Ok, Some(l)) => {
                let Ok(h) = l.parse::<rdy_model::Hash>() else {
                    out.push(format!("{}: landing {l} is no hash", ui.item));
                    continue;
                };
                let Some((_, rec)) = chain.iter().find(|(x, _)| *x == h) else {
                    out.push(format!(
                        "{}: acknowledged landing {l} is not stored",
                        ui.item
                    ));
                    continue;
                };
                if version != Some(rec.approved_version.unwrap_or(rec.proposal)) {
                    out.push(format!("{}: landing {l} is of another version", ui.item));
                }
                if rec.assurance != rdy_model::Assurance::Local
                    || rec.approved_by.actor != "human:qa"
                    || rec.relayed_by.is_some()
                    || rec.relay_evidence.is_some()
                {
                    out.push(format!(
                        "{}: landing {l} is not the person's own: {:?} by {}",
                        ui.item, rec.assurance, rec.approved_by.actor
                    ));
                }
                let want = rdy_model::ApprovalEvidence {
                    kind: rdy_model::EvidenceKind::Card,
                    options: ui.labels.clone(),
                    choice: Some(ui.label.clone()),
                    card_hash: ui.card_hash.parse().ok(),
                };
                if rec.evidence.as_ref() != Some(&want) {
                    out.push(format!(
                        "{}: landing {l} holds {:?}, and the page showed {want:?}",
                        ui.item, rec.evidence
                    ));
                }
            }
            (Outcome::Ok, None) => out.push(format!("{}: answered with no landing", ui.item)),
            (Outcome::Refused(code), _) if version.is_some_and(|v| landed.contains_key(&v)) => {
                out.push(format!("{}: refused {code}, and it landed", ui.item));
            }
            _ => {}
        }
    }
    out
}

/// [`ui_violations_of`] on a copy of the project at `dir`, and when `reindexed` after a reindex:
/// what the log alone rebuilds.
pub fn ui_violations(journal: &[Entry], dir: &Path, reindexed: bool) -> Vec<String> {
    on_copy(dir, |r| {
        if reindexed {
            r.reindex()
                .unwrap_or_else(|e| panic!("cannot reindex a copy of {}: {e}", dir.display()));
        }
        ui_violations_of(journal, r)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(kind: &str, severity: &str, blocks: &[&str], change: bool) -> Value {
        let side = if change {
            json!({"change": "ab12"})
        } else {
            json!({"landing": "cd34"})
        };
        json!({"kind": kind, "severity": severity, "status": "open", "blocks": blocks,
            "sides": [side, {"landing": "ef56"}]})
    }

    fn collide<'a>(actor: &'a str, change: &'a str, resolves: bool) -> Collide<'a> {
        Collide {
            actor,
            change,
            block: "c-N0743",
            base: "c3813e",
            view: actor,
            resolves,
        }
    }

    /// Seed 3 (fix round 1, finding 2): a3 wrote the block from the conflict's base while its view
    /// held it conflicted, so its change depends on the producer of canon's side and resolves the
    /// conflict (cres1). It collides with nobody; a5 and a6, which wrote from the base alone, do.
    #[test]
    fn sg5_a_write_that_resolves_a_conflict_is_no_collision() {
        let held = [
            collide("agent:a5", "c5", false),
            collide("agent:a3", "c3", true),
            collide("agent:a6", "c6", false),
        ];
        let pairs = collision_pairs(&held, |_, _| false);
        assert_eq!(
            pairs,
            BTreeSet::from([("c5".to_string(), "c6".to_string())])
        );
        // members of one alternative set never collide (D-84QSN)
        assert!(collision_pairs(&held, |_, _| true).is_empty());
    }

    /// Final review M9 (minors item 38), on a real store: a1 and a3 write the seed claim from
    /// its base; a3 includes a1's change, so its view holds the claim conflicted; a3 then writes
    /// it from the conflict's base, which resolves the conflict and depends on both sides
    /// (cres1). a5 and a6 write it from the seed base alone. a3's two changes are built on a
    /// side, so neither collides; a5 and a6 do.
    #[test]
    fn sg5_resolved_in_reads_a_conflict_resolution_from_the_store() {
        use crate::fixtures::{as_agent, land, project, seed_doc, version_of, write_as};
        use rdy_engine::Scope;
        use rdy_store::view::ViewOpKind;
        let (_d, mut r) = project();
        let (_doc, _section, c) = seed_doc(&mut r, "seed");
        land(&mut r, "seed").expect("land the seed");
        let base = version_of(&r, &Scope::Canon, &c);
        let upd = |b: &str, body: &str| json!([{"op": "update", "id": c, "base": b, "body": body}]);
        let put = |r: &mut Rdy, who: &str, b: &str| {
            write_as(r, &as_agent(&format!("agent:{who}"), who), who, upd(b, who))
                .unwrap_or_else(|e| panic!("{who}: {e}"))
                .change
        };
        let c1 = put(&mut r, "a1", &base);
        let c3a = put(&mut r, "a3", &base);
        let a3 = as_agent("agent:a3", "a3");
        r.store_mut()
            .view_append(
                "a3",
                vec![ViewOpKind::Include {
                    changes: vec![c1.parse().expect("a change id")],
                }],
                &a3.provenance(),
            )
            .expect("a3 includes a1's change");
        r.invalidate();
        assert!(
            !r.read()
                .conflicts(&Scope::View("a3".into()))
                .unwrap()
                .is_empty(),
            "a3 holds the claim conflicted"
        );
        let c3 = put(&mut r, "a3", &base);
        assert!(
            r.read()
                .conflicts(&Scope::View("a3".into()))
                .unwrap()
                .is_empty(),
            "the write from the base resolved it"
        );
        let c5 = put(&mut r, "a5", &base);
        let c6 = put(&mut r, "a6", &base);
        let st = r.read();
        assert!(
            resolved_in(&st, &c3, &c, &base, "a3"),
            "the resolving write"
        );
        assert!(
            resolved_in(&st, &c3a, &c, &base, "a3"),
            "a write its view resolved later"
        );
        for (ch, v) in [(&c5, "a5"), (&c6, "a6"), (&c1, "a1")] {
            assert!(
                !resolved_in(&st, ch, &c, &base, v),
                "{v} wrote from the base alone"
            );
        }
        let held: Vec<Collide<'_>> = [(&c3, "a3"), (&c5, "a5"), (&c6, "a6")]
            .into_iter()
            .map(|(ch, v)| Collide {
                actor: v,
                change: ch,
                block: &c,
                base: &base,
                view: v,
                resolves: resolved_in(&st, ch, &c, &base, v),
            })
            .collect();
        let pair = if c5 < c6 {
            (c5.clone(), c6.clone())
        } else {
            (c6.clone(), c5.clone())
        };
        assert_eq!(collision_pairs(&held, |_, _| false), BTreeSet::from([pair]));
    }

    #[test]
    fn sg5_new_blocking_canon_keys_by_kind_and_sorted_blocks() {
        let before = json!({"tensions": [row("fork", "blocking", &["c-2", "c-1"], false)]});
        let after = json!({"tensions": [
            row("fork", "blocking", &["c-1", "c-2"], false),
            row("duplicate_definition", "blocking", &["t-2", "t-1"], false),
            row("value_disagreement", "advisory", &["c-3"], false),
            row("edit_collision", "blocking", &["c-4"], true),
        ]});
        assert_eq!(
            new_blocking_canon(&before, &after),
            vec!["duplicate_definition on t-1, t-2".to_string()]
        );
        assert!(new_blocking_canon(&after, &before).is_empty());
    }

    /// A project whose daemon runs is not copied; the pid file here names this process.
    #[test]
    fn copy_of_refuses_a_project_whose_daemon_runs() {
        let keep = tempfile::tempdir().expect("tempdir");
        let dir = keep.path();
        let run = rdy_daemon::RunDir::of_project(dir);
        std::fs::create_dir_all(run.path()).unwrap();
        let record = rdy_daemon::sys::own_pid_record().expect("this process's record");
        std::fs::write(run.pid_file(), record).unwrap();

        let refused = std::panic::catch_unwind(|| copy_of(dir)).expect_err("a refusal");
        let text = refused.downcast_ref::<String>().expect("a panic message");
        assert!(text.contains(&dir.display().to_string()), "{text}");
        assert!(
            text.contains(&format!("pid {}", std::process::id())),
            "{text}"
        );

        std::fs::remove_file(run.pid_file()).unwrap();
        let (_copy, to) = copy_of(dir);
        assert!(rdy_daemon::RunDir::of_project(&to).path().is_dir());
    }

    #[test]
    fn an_error_of_copy_tree_names_the_path() {
        let keep = tempfile::tempdir().expect("tempdir");
        let (from, to) = (keep.path().join("from"), keep.path().join("to"));
        std::fs::create_dir(&from).unwrap();
        std::fs::create_dir(&to).unwrap();
        let e = copy_tree(&from, &to).expect_err("the target exists");
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
        let text = e.to_string();
        assert!(text.contains("create directory"), "{text}");
        assert!(text.contains(&to.display().to_string()), "{text}");
    }

    /// wx31b: a copy of the project keeps each link as a link of the same target, made through
    /// the platform's link seam: a directory alias and a file link, never the content they name.
    #[test]
    fn wx31b_oracle_copy_preserves_native_links() {
        let keep = tempfile::tempdir().expect("tempdir");
        let from = keep.path().join("from");
        std::fs::create_dir_all(from.join("real/inner")).unwrap();
        std::fs::write(from.join("real/inner/f.txt"), b"one").unwrap();
        std::fs::write(from.join("plain.txt"), b"two").unwrap();
        crate::platform::dir_alias(&from.join("real"), &from.join("alias")).expect("an alias");
        crate::platform::symlink(&from.join("plain.txt"), &from.join("file-link"))
            .expect("the symlink privilege is a machine prerequisite");
        let to = keep.path().join("to");
        copy_tree(&from, &to).expect("copy the tree");
        for name in ["alias", "file-link"] {
            let meta = std::fs::symlink_metadata(to.join(name)).unwrap();
            assert!(meta.file_type().is_symlink(), "{name} is still a link");
            assert_eq!(
                std::fs::read_link(to.join(name)).unwrap(),
                std::fs::read_link(from.join(name)).unwrap(),
                "{name} names the same target"
            );
        }
        if crate::platform::follow_refused(&to.join("alias")) {
            // a logon whose process policy refuses links a standard user made: following one
            // fails with 448 and nothing else, so the content check cannot run
            let refused = |p: PathBuf| std::fs::read(p).unwrap_err().raw_os_error();
            assert_eq!(refused(to.join("file-link")), Some(448));
            assert_eq!(refused(to.join("alias/inner/f.txt")), Some(448));
            eprintln!("wx31b: the link path was not exercised (error 448)");
            return;
        }
        assert_eq!(std::fs::read(to.join("file-link")).unwrap(), b"two");
        assert_eq!(std::fs::read(to.join("alias/inner/f.txt")).unwrap(), b"one");
        // the alias is not a second tree: a write through the copy's alias lands in the source
        std::fs::write(to.join("alias/inner/g.txt"), b"x").unwrap();
        assert!(from.join("real/inner/g.txt").is_file());
        assert!(std::fs::read(to.join("real/inner/g.txt")).is_err());
    }
}
