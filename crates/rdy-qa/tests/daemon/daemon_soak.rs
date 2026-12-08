//! The deep gate's memory soak: one served daemon, on a project of about 20,000 blocks, takes a
//! run of landings in the shape of agent traffic. Four views stay open at once: each cycle
//! proposes a new one, lands the oldest, and reads every other open view and its proposal
//! version. Those views sit on bases behind canon: the scopes the old engine copied whole. The
//! daemon is read once before any landing (landing 0) and after each cycle: its `RssAnon` and the
//! memory report of `rdy status --json` (the allocator's live bytes and the bytes the capped caches
//! hold). `rdy_qa::soak::check` then applies the 800 MiB limit and the level and growth rules. Deep gate only;
//! the readings are Linux ones, so other platforms skip with a line that says so.
//!
//! The r7001 tests measure the same daemon for the memory closure rule (D-J4WJW): the soak's own
//! growing canon and a canon of fixed size, judged by `rdy_qa::soak::closure`. With the feature
//! `qa-memory-census` each sample is also a census of who holds the memory, taken inside the
//! serving daemon; those tests need `RDY_BIN` to name a `rdy` built with that feature.
use rdy_qa::daemon::Served;
use rdy_qa::fixtures::deep;
use rdy_qa::platform;
use rdy_qa::skip::{Why, skip, skip_line};
use rdy_qa::soak::{Canon, ClosureSample, Sample, check, closure};
use std::io::Write;

const NAME: &str = "soak1_daemon_memory_stays_bounded_over_landings";
/// The landings of one soak; `RDY_QA_SOAK_LANDINGS` sets another count.
const LANDINGS: u64 = 40;
/// The seeded project: 20 folders of 10 docs, each with 97 claims (about 20,000 blocks), landed
/// on canon before the daemon starts.
const FOLDERS: usize = 20;
const DOCS_PER_FOLDER: usize = 10;
const CLAIMS_PER_DOC: usize = 97;

fn seed(project: &std::path::Path) {
    rdy_engine::testkit::generate_tree(project, FOLDERS, DOCS_PER_FOLDER, CLAIMS_PER_DOC);
    let mut r = rdy_engine::Rdy::open(project).expect("open the seeded project");
    rdy_qa::fixtures::land_with_a_tie(&mut r, "work");
}

fn landings() -> u64 {
    std::env::var("RDY_QA_SOAK_LANDINGS")
        .ok()
        .map(|v| {
            v.parse()
                .unwrap_or_else(|_| panic!("RDY_QA_SOAK_LANDINGS: {v:?} is not a count"))
        })
        .unwrap_or(LANDINGS)
}

/// A skip that never fails the run: the platform has no such reading, nothing is missing.
fn not_here(reason: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{}", skip_line(NAME, reason));
}

fn ok(s: &Served, args: &[&str]) -> serde_json::Value {
    let (ok, v) = s.json(args);
    assert!(ok, "rdy {args:?}: {v}");
    v
}

/// The views kept open at once: each cycle proposes one more and lands the oldest, so every
/// open view sits on a base behind canon.
const OPEN_VIEWS: usize = 4;

/// One pending proposal: its view, its `P-<id>@<n>` reference and its version's hash.
struct Pending {
    view: String,
    pref: String,
    /// The census names the versions it holds by hash.
    #[cfg_attr(not(feature = "qa-memory-census"), allow(dead_code))]
    id: String,
}

/// Proposes view `name`, as the human.
fn propose(s: &Served, name: &str, summary: &str) -> Pending {
    let p = ok(
        s,
        &[
            "--json",
            "propose",
            "--title",
            name,
            "--view",
            name,
            "--summary",
            summary,
        ],
    );
    Pending {
        view: name.to_string(),
        pref: p["ref"].as_str().expect("a proposal ref").to_string(),
        id: p["id"].as_str().expect("a proposal version").to_string(),
    }
}

/// Writes one new doc in view `name` and proposes the view, as the human.
fn propose_view(s: &Served, name: &str) -> Pending {
    ok(
        s,
        &[
            "--json", "new", "doc", name, "--title", name, "--view", name,
        ],
    );
    propose(s, name, "Adds one doc.")
}

/// Approves proposal version `pref`, as the human.
fn approve(s: &Served, pref: &str) {
    let o = s.rdy(&["approve", pref]);
    assert!(
        o.status.success(),
        "approve {pref}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// An agent's reads of an open view and its proposal version: the scopes the old engine copied
/// whole once the view's base fell behind canon. Returns the three replies.
fn read_open(s: &Served, view: &str, pref: &str) -> [serde_json::Value; 3] {
    [
        ok(s, &["--json", "suspects", "--scope", view]),
        ok(s, &["--json", "plan", "--view", view]),
        ok(s, &["--json", "diff", "canon", &format!("proposal:{pref}")]),
    ]
}

/// One soak cycle: propose a new view; past [`OPEN_VIEWS`] open, land the oldest (one landing);
/// then read every other open view and its proposal. Returns whether the cycle landed.
fn cycle(s: &Served, open: &mut Vec<Pending>, n: u64) -> bool {
    let proposed = propose_view(s, &format!("soak-{n}"));
    land_and_read(s, open, proposed)
}

/// The rest of a cycle that proposed `proposed`: past [`OPEN_VIEWS`] open, land the oldest, then
/// read every other open view but the newest. Returns whether it landed.
fn land_and_read(s: &Served, open: &mut Vec<Pending>, proposed: Pending) -> bool {
    open.push(proposed);
    let landed = open.len() > OPEN_VIEWS;
    if landed {
        let oldest = open.remove(0);
        approve(s, &oldest.pref);
    }
    for p in &open[..open.len() - 1] {
        read_open(s, &p.view, &p.pref);
    }
    landed
}

/// One reading of the daemon after `landing` landings: `RssAnon` and the status memory report.
/// `None` when the daemon reports no live bytes (glibc's counters only).
fn sample(s: &Served, pid: u32, landing: u64) -> Option<Sample> {
    let v = ok(s, &["--json", "status"]);
    let mem = &v["memory"];
    let live = mem["live_bytes"].as_u64()?;
    let cache = mem["capped_cache_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("status has no capped_cache_bytes: {v}"));
    assert_eq!(s.daemon_pid(), Some(pid), "the same daemon served the soak");
    let rss_anon = platform::rss_anon_bytes(pid).expect("RssAnon of the daemon");
    let sample = Sample {
        landing,
        rss_anon,
        live,
        cache,
    };
    eprintln!(
        "soak landing {landing}: RssAnon {rss_anon} live {live} cache {cache} net {}",
        sample.net()
    );
    Some(sample)
}

#[test]
fn soak1_daemon_memory_stays_bounded_over_landings() {
    if !deep() {
        skip(
            NAME,
            Why::DeepOnly,
            "runs in a deep gate only (RDY_QA_DEEP=1)",
        );
        return;
    }
    let s = Served::seeded(seed);
    // the served status carries the daemon's memory report on every platform
    let first = ok(&s, &["--json", "status"]);
    assert!(
        first["memory"]["capped_cache_bytes"].is_u64(),
        "the served status has no memory report: {first}"
    );
    assert_eq!(
        first["memory"]["live_bytes"].is_u64(),
        cfg!(all(target_os = "linux", target_env = "gnu")),
        "{first}"
    );
    let pid = s.daemon_pid().expect("a served daemon");
    if platform::rss_anon_bytes(pid).is_none() {
        not_here("RssAnon is read from /proc/<pid>/status, on Linux only");
        s.stop();
        return;
    }
    // landing 0: canon built and read, no landing yet
    ok(&s, &["--json", "suspects"]);
    let Some(zero) = sample(&s, pid, 0) else {
        not_here("the daemon reports no live bytes (glibc's allocator counters only)");
        s.stop();
        return;
    };
    let mut samples = vec![zero];
    let (mut open, mut landed, mut n) = (vec![], 0, 0);
    while landed < landings() {
        n += 1;
        if cycle(&s, &mut open, n) {
            landed += 1;
        }
        samples.extend(sample(&s, pid, landed));
    }
    s.stop();
    if let Err(e) = check(&samples) {
        panic!("memory soak: {e}");
    }
}

// ---- r7001: a canon of fixed size, and the closure rule

/// The views a fixed-size canon's edits go round, and the claims each rewrites: five of each, so
/// that with four proposals pending one view is always free, and no two views touch one claim.
const FIXED_VIEWS: u64 = 5;

/// The fixed claims' sentences: five subjects with no word in common, so that no edit of one
/// is a tension or a neighbour of another.
const FIXED_SUBJECTS: [&str; FIXED_VIEWS as usize] = [
    "Harbor cranes lift containers",
    "Orchard bees visit blossoms",
    "Glacier ice stores winters",
    "Violin strings wear slowly",
    "Bakery ovens warm early",
];

/// Claim `k`'s body with `word`, one of two words of one length.
fn fixed_body(k: u64, word: &str) -> String {
    format!("{} {word}.", FIXED_SUBJECTS[k as usize])
}

/// Writes and lands [`FIXED_VIEWS`] docs of one claim each, and returns the claims' ids.
fn fixed_targets(project: &std::path::Path) -> Vec<String> {
    let mut r = rdy_engine::Rdy::open(project).expect("open the seeded project");
    let ops = (0..FIXED_VIEWS)
        .flat_map(|k| {
            let (d, s, c) = (format!("$d{k}"), format!("$s{k}"), format!("$c{k}"));
            [
                serde_json::json!({"op": "create", "type": "doc", "id": d, "fields":
                    {"name": format!("fixed-{k}"), "title": format!("Fixed {k}"), "doc_type": "page"}}),
                serde_json::json!({"op": "create", "type": "section", "id": s, "parent": d,
                    "fields": {"title": "S"}}),
                serde_json::json!({"op": "create", "type": "claim", "id": c, "parent": s,
                    "body": fixed_body(k, "alpha")}),
            ]
        })
        .collect();
    let written = r
        .write(
            &rdy_qa::fixtures::writer(),
            rdy_engine::WriteRequest {
                view: "targets".into(),
                ops: serde_json::from_value(serde_json::Value::Array(ops)).expect("ops"),
                justification: None,
                message: String::new(),
            },
        )
        .expect("write the fixed claims");
    rdy_qa::fixtures::land_with_a_tie(&mut r, "targets");
    (0..FIXED_VIEWS)
        .map(|k| written.created[&format!("$c{k}")].clone())
        .collect()
}

/// `rdy edit <id> --view <view>` as the human, swapping the claim's body `from` for `to`.
fn rewrite(s: &Served, view: &str, id: &str, from: &str, to: &str) {
    use crate::daemon_children::child_fixture;
    let mut cmd = rdy_qa::fixtures::rdy_command();
    cmd.arg("--project")
        .arg(s.dir.path())
        .args(["--json", "edit", id, "--view", view])
        .env_remove("RDY_ACTOR")
        .env_remove("RDY_RUN")
        .env_remove("RDY_NO_DAEMON")
        .envs(s.env_pairs());
    let script = format!("replace {from}\t{to}\n");
    child_fixture::set_editor(&mut cmd, &script);
    let out = child_fixture::edit_output(&mut cmd).expect("run rdy edit");
    assert!(
        out.status.success(),
        "edit {id} in {view}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// One cycle of the fixed-size canon, `n` from 1: rewrite the next view's claim to the other
/// word, propose that view, then land and read as a soak cycle does. Returns whether it landed.
fn fixed_cycle(s: &Served, targets: &[String], open: &mut Vec<Pending>, n: u64) -> bool {
    let k = (n - 1) % FIXED_VIEWS;
    let view = format!("fx-{k}");
    // every use of a view swaps its claim's word back
    let (from, to) = if ((n - 1) / FIXED_VIEWS).is_multiple_of(2) {
        ("alpha", "omega")
    } else {
        ("omega", "alpha")
    };
    let (from, to) = (fixed_body(k, from), fixed_body(k, to));
    rewrite(s, &view, &targets[k as usize], &from, &to);
    let proposed = propose(s, &view, "Rewrites one claim.");
    land_and_read(s, open, proposed)
}

/// The seed of the soak's size with the fixed claims.
fn seeded_fixed() -> (Served, Vec<String>) {
    let mut targets = vec![];
    let s = Served::seeded(|project| {
        seed(project);
        targets = fixed_targets(project);
    });
    (s, targets)
}

/// Landing 0 of a closure run: the daemon with canon built and read. `None`, with a skip line,
/// where the platform gives no reading.
fn closure_start(s: &Served, name: &str) -> Option<(u32, Sample)> {
    ok(s, &["--json", "suspects"]);
    let pid = s.daemon_pid().expect("a served daemon");
    let first = platform::rss_anon_bytes(pid).and_then(|_| sample(s, pid, 0));
    if first.is_none() {
        let line = skip_line(
            name,
            "RssAnon and the allocator's live bytes are read on Linux with glibc only",
        );
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
    first.map(|sample| (pid, sample))
}

/// The fixed-size canon's closure run (D-J4WJW): net memory is flat after landing 5.
#[test]
fn r7001_fixed_canon_soak_closure() {
    const NAME: &str = "r7001_fixed_canon_soak_closure";
    if !deep() {
        skip(
            NAME,
            Why::DeepOnly,
            "runs in a deep gate only (RDY_QA_DEEP=1)",
        );
        return;
    }
    let (s, targets) = seeded_fixed();
    let Some((pid, zero)) = closure_start(&s, NAME) else {
        s.stop();
        return;
    };
    let of = |sample: Sample| ClosureSample {
        landing: sample.landing,
        live: sample.live,
        cache: sample.cache,
        required: None,
    };
    let mut samples = vec![of(zero)];
    let (mut open, mut landed, mut n) = (vec![], 0, 0);
    while landed < landings() {
        n += 1;
        if fixed_cycle(&s, &targets, &mut open, n) {
            landed += 1;
        }
        samples.extend(sample(&s, pid, landed).map(of));
    }
    s.stop();
    match closure(&samples, Canon::Fixed) {
        Ok(found) => eprintln!("fixed canon closure: {found:?}"),
        Err(e) => panic!("fixed canon closure: {e}"),
    }
}

// ---- r7001: the census inside the serving daemon

#[cfg(feature = "qa-memory-census")]
mod census {
    use super::*;
    use rdy_qa::daemon::checkpoint;
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};

    /// A seed of 2 folders of 2 docs of 6 claims, and the blocks it holds.
    const SMALL: (usize, usize, usize) = (2, 2, 6);
    const SMALL_BLOCKS: u64 = 34;
    /// The blocks of the soak's own seed: 20 folders and 200 docs of one section and 97 claims.
    const SOAK_BLOCKS: u64 = 19_820;

    /// The landings the closure report prints in full.
    const HIGHLIGHTED: [u64; 13] = [0, 1, 5, 6, 7, 8, 9, 10, 40, 100, 200, 300, 400];

    fn small(project: &std::path::Path) {
        rdy_engine::testkit::generate_tree(project, SMALL.0, SMALL.1, SMALL.2);
        let mut r = rdy_engine::Rdy::open(project).expect("open the seeded project");
        rdy_qa::fixtures::land_with_a_tie(&mut r, "work");
    }

    /// One census of the serving daemon, refused unless it is that daemon's own settled
    /// checkpoint: the whole status reply and the census in it.
    fn census(s: &Served) -> (Value, Value) {
        let v = ok(s, &["--json", "status"]);
        let pid = s.daemon_pid().expect("a served daemon");
        assert_ne!(pid, std::process::id(), "the census is of a served daemon");
        let census = checkpoint(&v, pid, rdy_daemon::BUILD)
            .unwrap_or_else(|e| {
                panic!("{e} (RDY_BIN must name a rdy built with --features qa-memory-census)")
            })
            .clone();
        (v, census)
    }

    fn count(census: &Value, key: &str) -> u64 {
        census["counts"][key]
            .as_u64()
            .unwrap_or_else(|| panic!("no count {key}: {}", census["counts"]))
    }

    fn lru(census: &Value) -> BTreeSet<&str> {
        census["proposal_lru"]
            .as_array()
            .expect("the proposal cache's versions")
            .iter()
            .map(|v| v.as_str().expect("a version"))
            .collect()
    }

    /// r7001: the census of the daemon that serves the soak's own sequence, on a small seed:
    /// each landing adds five blocks to canon and one open view, four proposals stay pending,
    /// the capped caches stay capped, and the newest pending version, which the sequence never
    /// reads, is the one the proposal cache does not hold.
    #[test]
    fn r7001_served_sequence_and_owners_match_the_soak() {
        const LANDED: u64 = 7;
        let s = Served::seeded(small);
        ok(&s, &["--json", "suspects"]);
        let (_, zero) = census(&s);
        assert_eq!(count(&zero, "canon_blocks"), SMALL_BLOCKS);
        assert_eq!(count(&zero, "pending_proposals"), 0);
        let (mut open, mut landed, mut n) = (vec![], 0, 0);
        let mut previous = Owners::new();
        while landed < LANDED {
            n += 1;
            if !cycle(&s, &mut open, n) {
                continue;
            }
            landed += 1;
            let (c, sample) = measure(&s, landed, &mut previous);
            // the closure rule's reading is there wherever the allocator's live bytes are
            assert_eq!(
                sample.is_some(),
                cfg!(all(target_os = "linux", target_env = "gnu"))
            );
            for (key, want) in [
                ("canon_blocks", SMALL_BLOCKS + 5 * landed),
                ("pending_proposals", OPEN_VIEWS as u64),
                ("open_views", landed + 5),
                ("open_active_views", OPEN_VIEWS as u64),
                ("open_empty_views", landed + 1),
                ("closed_views", 0),
                ("clear_calls", 0),
            ] {
                assert_eq!(count(&c, key), want, "{key} at landing {landed}");
            }
            assert!(count(&c, "proposal_lru") <= 4 && count(&c, "landing_lru") <= 4);
            assert!(count(&c, "coverage_previous") <= 8, "{}", c["counts"]);
            let held = lru(&c);
            let (newest, older) = open.split_last().expect("pending proposals");
            assert!(!held.contains(newest.id.as_str()), "{held:?}");
            for p in older {
                assert!(held.contains(p.id.as_str()), "{}: {held:?}", p.pref);
            }
        }
        // the coverage the replies work out on their own is read by their callers
        let (_, last) = census(&s);
        let callers: Vec<&String> = last["callers"]
            .as_object()
            .expect("callers")
            .keys()
            .collect();
        eprintln!("callers: {}", last["callers"]);
        // a view's coverage is read by the landing's change scoring, its position by the replies
        for read in [
            "coverage_issues(view) ",
            "scope_rollup(view) ",
            "version_position(view) ",
        ] {
            assert!(callers.iter().any(|c| c.starts_with(read)), "{callers:?}");
        }
        s.stop();
    }

    /// Whether the counts of a canon of fixed size are those at its warm-up.
    fn fixed_shape(warm: &Value, now: &Value) -> Result<(), String> {
        for key in [
            "canon_blocks",
            "pending_proposals",
            "open_views",
            "open_active_views",
            "open_empty_views",
            "closed_views",
            "plan_heads",
        ] {
            let (then, now) = (count(warm, key), count(now, key));
            if then != now {
                return Err(format!("{key} moved from {then} to {now}"));
            }
        }
        Ok(())
    }

    fn view_names(s: &Served) -> BTreeSet<String> {
        let v = ok(s, &["--json", "view", "ls", "--all"]);
        v["views"]
            .as_array()
            .unwrap_or_else(|| panic!("a list of views: {v}"))
            .iter()
            .map(|view| view["name"].as_str().expect("a view name").to_string())
            .collect()
    }

    fn canon_ids(project: &std::path::Path) -> BTreeSet<String> {
        let r = rdy_engine::Rdy::open(project).expect("open the stopped project");
        let canon = r
            .read()
            .materialized(&rdy_engine::Scope::Canon)
            .expect("canon");
        canon.iter().map(|b| b.id.to_string()).collect()
    }

    /// r7001: a canon of fixed size stays of fixed size through the reuse of its five views:
    /// the same blocks, views and plan references, four proposals pending, and every read the
    /// same before and after a sample. A cycle that adds a doc instead is told apart.
    #[test]
    fn r7001_fixed_canon_counts_stay_constant() {
        let (mut targets, mut seeded) = (vec![], BTreeSet::new());
        let s = Served::seeded(|project| {
            small(project);
            targets = fixed_targets(project);
            seeded = canon_ids(project);
        });
        let mut open = vec![];
        // warm-up: all five views made, one landing
        for n in 1..=FIXED_VIEWS {
            fixed_cycle(&s, &targets, &mut open, n);
        }
        let (_, warm) = census(&s);
        let views = view_names(&s);
        assert_eq!(count(&warm, "pending_proposals"), OPEN_VIEWS as u64);
        // every view reused, one claim swapped back
        for n in FIXED_VIEWS + 1..=2 * FIXED_VIEWS + 2 {
            assert!(fixed_cycle(&s, &targets, &mut open, n));
            let (_, now) = census(&s);
            fixed_shape(&warm, &now).unwrap_or_else(|e| panic!("cycle {n}: {e}"));
        }
        assert_eq!(view_names(&s), views);
        let older = &open[..open.len() - 1];
        let read = |s: &Served| -> BTreeMap<String, [Value; 3]> {
            older
                .iter()
                .map(|p| (p.pref.clone(), read_open(s, &p.view, &p.pref)))
                .collect()
        };
        let before = read(&s);
        census(&s);
        assert_eq!(read(&s), before, "a sample changed what a read gives");
        s.stop();
        assert_eq!(canon_ids(s.dir.path()), seeded);

        // a doc-per-cycle sequence is not a canon of fixed size
        let grows = propose_view(&s, "grows");
        approve(&s, &grows.pref);
        let (_, grown) = census(&s);
        let refused = fixed_shape(&warm, &grown).expect_err("a growing canon passed as fixed");
        assert!(refused.contains("canon_blocks"), "{refused}");
        s.stop();
    }

    /// Each owner's entries and bytes at the last highlighted landing.
    type Owners = BTreeMap<String, (i64, i64)>;

    /// One sample of the growing canon: the census, and the closure rule's reading of it (`None`
    /// where the daemon reports no live bytes). It prints the reading, and at a highlighted
    /// landing the whole census and each owner's change since the one before.
    fn measure(s: &Served, landing: u64, previous: &mut Owners) -> (Value, Option<ClosureSample>) {
        let (v, c) = census(s);
        let live = v["memory"]["live_bytes"].as_u64();
        let cache = v["memory"]["capped_cache_bytes"]
            .as_u64()
            .expect("capped cache bytes");
        let required = c["required_state_bytes"]["total"]
            .as_u64()
            .expect("the required state");
        eprintln!(
            "census landing {landing}: live {live:?} cache {cache} required {required} residual {}",
            c["residual_bytes"]
        );
        if HIGHLIGHTED.contains(&landing) {
            eprintln!("census at {landing}: {c}");
            for row in c["owners"].as_array().expect("owners") {
                let owner = row["owner"].as_str().expect("an owner").to_string();
                let now = (
                    row["entries"].as_i64().expect("entries"),
                    row["inclusive_bytes"].as_i64().expect("bytes"),
                );
                let was = previous.insert(owner.clone(), now).unwrap_or(now);
                eprintln!(
                    "owner {owner} at {landing}: {} entries ({:+}), {} bytes ({:+}), {} alone",
                    now.0,
                    now.0 - was.0,
                    now.1,
                    now.1 - was.1,
                    row["exclusive_bytes"]
                );
            }
        }
        let sample = live.map(|live| ClosureSample {
            landing,
            live,
            cache,
            required: Some(required),
        });
        (c, sample)
    }

    /// The growing canon's closure run (D-J4WJW): the soak's own sequence, with net memory less
    /// the required state flat after landing 5 and that counter growing by at most 64 KiB a
    /// landing.
    #[test]
    fn r7001_growing_canon_soak_closure() {
        const NAME: &str = "r7001_growing_canon_soak_closure";
        if !deep() {
            skip(
                NAME,
                Why::DeepOnly,
                "runs in a deep gate only (RDY_QA_DEEP=1)",
            );
            return;
        }
        let s = Served::seeded(seed);
        let Some((pid, _)) = closure_start(&s, NAME) else {
            s.stop();
            return;
        };
        let mut previous = Owners::new();
        let mut samples: Vec<ClosureSample> = vec![];
        let (zero, sample) = measure(&s, 0, &mut previous);
        assert_eq!(count(&zero, "canon_blocks"), SOAK_BLOCKS);
        samples.extend(sample);
        let (mut open, mut landed, mut n) = (vec![], 0, 0);
        while landed < landings() {
            n += 1;
            if cycle(&s, &mut open, n) {
                landed += 1;
            }
            // warm-up cycles propose and land nothing, so cycles are counted apart
            eprintln!("census cycle {n}: {landed} landings");
            let (c, sample) = measure(&s, landed, &mut previous);
            assert_eq!(count(&c, "canon_blocks"), SOAK_BLOCKS + 5 * landed);
            assert_eq!(count(&c, "closed_views"), 0);
            if landed > 0 {
                assert_eq!(count(&c, "open_views"), landed + 5);
            }
            samples.extend(sample);
            assert_eq!(s.daemon_pid(), Some(pid), "the same daemon served the soak");
        }
        s.stop();
        match closure(&samples, Canon::Growing) {
            Ok(found) => eprintln!("growing canon closure: {found:?}"),
            Err(e) => panic!("growing canon closure: {e}"),
        }
    }
}
