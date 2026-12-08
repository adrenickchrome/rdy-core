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
//! growing canon and a canon of fixed size, each with the soak's sequence ([`Traffic::Original`])
//! and with the supplemental one ([`Traffic::Supplemental`]: review links, old-landing reads, an
//! export and a dump after each landing), judged by `rdy_qa::soak::closure`, which takes off net
//! only the capped-cache bytes the census reconciled. Every sample is written to a records file
//! as it is taken (`RDY_QA_SOAK_RECORDS` names the folder). With the feature `qa-memory-census`
//! a sample is a census of who holds the memory, taken inside the serving daemon, and `RDY_BIN`
//! must name a `rdy` built with that feature; without it the same runs give the ordinary build's
//! curve and no closure verdict, and refuse an instrumented daemon.
use rdy_qa::daemon::Served;
use rdy_qa::fixtures::deep;
use rdy_qa::platform;
use rdy_qa::skip::{Why, skip, skip_line};
use rdy_qa::soak::{Canon, ClosureSample, Sample, check, closure};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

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

// ---- r7001: the closure runs, their traffic and their records

/// Which commands a closure run's cycle runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Traffic {
    /// The soak's own sequence, and nothing else.
    Original,
    /// The soak's own sequence and, after each landing, [`supplement`].
    Supplemental,
}

/// The build whose readings a run records: the instrumented one or the ordinary one.
const KIND: &str = if cfg!(feature = "qa-memory-census") {
    "census"
} else {
    "ordinary"
};

/// The blocks of the soak's own seed: 20 folders and 200 docs of one section and 97 claims.
const SOAK_BLOCKS: u64 = 19_820;

/// How far back the supplemental sequence's older landing read goes: past every base that the
/// soak's own approvals read.
const OLD_LANDINGS: &str = "10";

/// The supplemental traffic of one landing (D-J4WJW), each reply taken before the next command:
/// the review link of the newest pending proposal, opened as a person opens it; two reads of old
/// landings, the one before the head and the tenth newest (the first, while there are fewer);
/// an export of canon; and a dump. `scratch` takes the export and the dump, which are removed
/// again.
fn supplement(s: &Served, newest: &Pending, scratch: &Path, landed: u64) {
    let proposal = format!("proposal:{}", newest.pref);
    let link = ok(s, &["--json", "site", "--scope", &proposal]);
    let url = link["url"].as_str().expect("a review link");
    let page = rdy_qa::http::get(url);
    assert_eq!(page.status, 200, "{url} (transport: {})", page.transport);

    let log = ok(s, &["--json", "log", "--limit", OLD_LANDINGS]);
    let landings: Vec<String> = log
        .as_array()
        .unwrap_or_else(|| panic!("a log: {log}"))
        .iter()
        .map(|l| format!("landing:{}", l["landing"].as_str().expect("a landing")))
        .collect();
    ok(s, &["--json", "diff", &landings[1], "canon"]);
    let oldest = landings.last().expect("a landing");
    ok(s, &["--json", "suspects", "--scope", oldest]);

    let export = scratch.join(format!("export-{landed}"));
    let out = export.to_str().expect("a path");
    ok(s, &["--json", "export", "--format", "md", "--out", out]);
    std::fs::remove_dir_all(&export).expect("remove the export");
    let dump = scratch.join(format!("dump-{landed}"));
    ok(s, &["--json", "dump", dump.to_str().expect("a path")]);
    std::fs::remove_file(&dump).expect("remove the dump");
}

/// The folder the records go to.
fn records_dir() -> PathBuf {
    std::env::var_os("RDY_QA_SOAK_RECORDS").map_or_else(
        || Path::new(env!("CARGO_TARGET_TMPDIR")).join("soak-records"),
        PathBuf::from,
    )
}

/// A run's raw readings: one JSON line a sample, written as each is taken, so a run that fails
/// keeps every sample before the failure. The two builds write files of their own.
struct Records {
    path: PathBuf,
    run: &'static str,
    canon: Canon,
    traffic: Traffic,
    /// The daemon binary and the hash of its bytes.
    binary: (String, String),
    /// Each owner's entries and bytes at the last highlighted landing.
    #[cfg(feature = "qa-memory-census")]
    owners: std::collections::BTreeMap<String, (i64, i64)>,
}

impl Records {
    /// A new file in `dir` for run `run`; no run writes over another's.
    fn create(dir: &Path, run: &'static str, canon: Canon, traffic: Traffic) -> Records {
        std::fs::create_dir_all(dir).expect("the records folder");
        let path = (1..)
            .map(|n| dir.join(format!("{run}.{KIND}.{n}.jsonl")))
            .find(|p| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(p)
                    .is_ok()
            })
            .expect("a free records file");
        let bin = rdy_qa::fixtures::rdy_bin();
        let bytes = std::fs::read(&bin).expect("read the daemon binary");
        Records {
            path,
            run,
            canon,
            traffic,
            binary: (
                bin.display().to_string(),
                rdy_model::Hash::of(&bytes).to_string(),
            ),
            #[cfg(feature = "qa-memory-census")]
            owners: Default::default(),
        }
    }

    fn write(&self, record: Value) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .expect("open the records");
        // one call a line: a run that dies keeps whole lines
        file.write_all(format!("{record}\n").as_bytes())
            .expect("write a record");
    }

    /// The records written so far.
    fn read(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.path)
            .expect("the records")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a record"))
            .collect()
    }
}

/// One sample of a closure run: the census (instrumented build only) and the closure rule's
/// reading of it (`None` where the daemon reports no live bytes).
struct Reading {
    census: Option<Value>,
    sample: Option<ClosureSample>,
}

/// Reads daemon `pid` after cycle `cycle` and `landing` landings, and records the raw reading.
/// The instrumented build takes only its own settled checkpoint of that daemon; the ordinary
/// build refuses a daemon that is instrumented.
fn observe(s: &Served, pid: u32, cycle: u64, landing: u64, records: &mut Records) -> Reading {
    let v = ok(s, &["--json", "status"]);
    assert_eq!(s.daemon_pid(), Some(pid), "the same daemon served the run");
    #[cfg(feature = "qa-memory-census")]
    let census = Some(
        rdy_qa::daemon::checkpoint(&v, pid, rdy_daemon::BUILD)
            .unwrap_or_else(|e| {
                panic!("{e} (RDY_BIN must name a rdy built with --features qa-memory-census)")
            })
            .clone(),
    );
    #[cfg(not(feature = "qa-memory-census"))]
    let census: Option<Value> = {
        rdy_qa::daemon::uninstrumented(&v).unwrap_or_else(|e| panic!("{e}"));
        None
    };
    let rss_anon = platform::rss_anon_bytes(pid);
    let live = v["memory"]["live_bytes"].as_u64();
    let cache = v["memory"]["capped_cache_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("status has no capped_cache_bytes: {v}"));
    records.write(json!({
        "run": records.run,
        "kind": KIND,
        "canon": format!("{:?}", records.canon).to_lowercase(),
        "traffic": format!("{:?}", records.traffic).to_lowercase(),
        "cycle": cycle,
        "landing": landing,
        "pid": pid,
        "build": rdy_daemon::BUILD,
        "binary": records.binary.0,
        "binary_hash": records.binary.1,
        "rss_anon": rss_anon,
        "live_bytes": live,
        "capped_cache_bytes": cache,
        "census": census,
    }));
    let required = census
        .as_ref()
        .and_then(|c| c["required_state_bytes"]["total"].as_u64());
    eprintln!(
        "{} cycle {cycle} landing {landing}: RssAnon {rss_anon:?} live {live:?} cache {cache} \
         required {required:?}",
        records.run
    );
    #[cfg(feature = "qa-memory-census")]
    if let Some(c) = &census {
        census::summarise(c, landing, &mut records.owners);
    }
    let sample = live.map(|live| ClosureSample::read(landing, live, cache, census.as_ref()));
    Reading { census, sample }
}

/// Runs the soak's sequence (the growing canon's, or with `targets` the fixed-size canon's) to
/// `landings` landings on `s`, with `traffic`, and records every sample. `each` sees each
/// sample's cycle, landings and census.
fn drive(
    s: &Served,
    targets: Option<&[String]>,
    landings: u64,
    records: &mut Records,
    mut each: impl FnMut(u64, u64, Option<&Value>),
) -> Vec<ClosureSample> {
    let pid = s.daemon_pid().expect("a served daemon");
    let scratch = tempfile::tempdir().expect("a folder for exports and dumps");
    let mut samples = vec![];
    let mut take = |cycle, landed, records: &mut Records| {
        let r = observe(s, pid, cycle, landed, records);
        each(cycle, landed, r.census.as_ref());
        samples.extend(r.sample);
    };
    take(0, 0, records);
    let (mut open, mut landed, mut n) = (vec![], 0, 0);
    while landed < landings {
        n += 1;
        let did = match targets {
            Some(targets) => fixed_cycle(s, targets, &mut open, n),
            None => cycle(s, &mut open, n),
        };
        if did {
            landed += 1;
            if records.traffic == Traffic::Supplemental {
                let newest = open.last().expect("a pending proposal");
                supplement(s, newest, scratch.path(), landed);
            }
        }
        take(n, landed, records);
    }
    samples
}

/// The growing canon's counts after `landed` landings on a seed of `seed_blocks`.
fn growing_shape(c: &Value, seed_blocks: u64, landed: u64) {
    let count = |key: &str| c["counts"][key].as_u64().expect("a count");
    assert_eq!(count("canon_blocks"), seed_blocks + 5 * landed);
    assert_eq!(count("closed_views"), 0);
    if landed > 0 {
        assert_eq!(count("open_views"), landed + 5);
    }
}

/// One closure run (D-J4WJW), deep gate only: the soak's seed, its sequence with `traffic`, and
/// the closure rule over its samples. The ordinary build reconciles no cache bytes and has no
/// required-state counter: it records the curve and gives no verdict.
fn closure_run(name: &'static str, canon: Canon, traffic: Traffic) {
    if !deep() {
        skip(
            name,
            Why::DeepOnly,
            "runs in a deep gate only (RDY_QA_DEEP=1)",
        );
        return;
    }
    let (s, targets) = match canon {
        Canon::Fixed => {
            let (s, targets) = seeded_fixed();
            (s, Some(targets))
        }
        Canon::Growing => (Served::seeded(seed), None),
    };
    ok(&s, &["--json", "suspects"]);
    let pid = s.daemon_pid().expect("a served daemon");
    let readable = platform::rss_anon_bytes(pid).is_some()
        && ok(&s, &["--json", "status"])["memory"]["live_bytes"].is_u64();
    if !readable {
        let line = skip_line(
            name,
            "RssAnon and the allocator's live bytes are read on Linux with glibc only",
        );
        let _ = writeln!(std::io::stderr().lock(), "{line}");
        s.stop();
        return;
    }
    let mut records = Records::create(&records_dir(), name, canon, traffic);
    eprintln!("{name}: records in {}", records.path.display());
    let samples = drive(
        &s,
        targets.as_deref(),
        landings(),
        &mut records,
        |_, landed, c| {
            if let (Canon::Growing, Some(c)) = (canon, c) {
                growing_shape(c, SOAK_BLOCKS, landed);
            }
        },
    );
    s.stop();
    if !cfg!(feature = "qa-memory-census") {
        eprintln!("{name}: the ordinary build reconciles no cache bytes: no closure verdict");
        return;
    }
    match closure(&samples, canon) {
        Ok(found) => eprintln!("{name}: {found:?}"),
        Err(e) => panic!("{name}: {e}"),
    }
}

#[test]
fn r7001_fixed_canon_soak_closure() {
    closure_run(
        "r7001_fixed_canon_soak_closure",
        Canon::Fixed,
        Traffic::Original,
    );
}

#[test]
fn r7001_growing_canon_soak_closure() {
    closure_run(
        "r7001_growing_canon_soak_closure",
        Canon::Growing,
        Traffic::Original,
    );
}

#[test]
fn r7001_fixed_canon_supplemental_closure() {
    const NAME: &str = "r7001_fixed_canon_supplemental_closure";
    closure_run(NAME, Canon::Fixed, Traffic::Supplemental);
}

#[test]
fn r7001_growing_canon_supplemental_closure() {
    const NAME: &str = "r7001_growing_canon_supplemental_closure";
    closure_run(NAME, Canon::Growing, Traffic::Supplemental);
}

/// A seed of 2 folders of 2 docs of 6 claims, and the blocks it holds.
const SMALL: (usize, usize, usize) = (2, 2, 6);
#[cfg(feature = "qa-memory-census")]
const SMALL_BLOCKS: u64 = 34;

fn small(project: &Path) {
    rdy_engine::testkit::generate_tree(project, SMALL.0, SMALL.1, SMALL.2);
    let mut r = rdy_engine::Rdy::open(project).expect("open the seeded project");
    rdy_qa::fixtures::land_with_a_tie(&mut r, "work");
}

/// r7001: the fixed-size canon's run records every sample of every cycle, with the cycle, the
/// landings, the daemon's process and build and its `RssAnon`. In the instrumented build each
/// record is that daemon's own settled checkpoint with its whole census, the same path as the
/// growing canon's; the ordinary build's records are apart and hold no census.
#[test]
fn r7001_a_fixed_run_records_every_checkpoint() {
    const LANDED: u64 = 3;
    let mut targets = vec![];
    let s = Served::seeded(|project| {
        small(project);
        targets = fixed_targets(project);
    });
    ok(&s, &["--json", "suspects"]);
    let dir = tempfile::tempdir().unwrap();
    let mut records = Records::create(dir.path(), "pin", Canon::Fixed, Traffic::Original);
    let mut seen = vec![];
    drive(
        &s,
        Some(&targets),
        LANDED,
        &mut records,
        |cycle, landed, c| {
            seen.push((cycle, landed, c.cloned()));
        },
    );
    let pid = s.daemon_pid().expect("a served daemon");
    s.stop();

    let name = records.path.file_name().unwrap().to_str().unwrap();
    assert!(name.contains(KIND), "{name}");
    let written = records.read();
    // landing 0, four warm-up cycles that land nothing, then one landing a cycle
    let want: Vec<(u64, u64)> = (0..=4 + LANDED).map(|n| (n, n.saturating_sub(4))).collect();
    let got: Vec<(u64, u64)> = written
        .iter()
        .map(|r| (r["cycle"].as_u64().unwrap(), r["landing"].as_u64().unwrap()))
        .collect();
    assert_eq!(got, want);
    for (record, (cycle, landed, census)) in written.iter().zip(&seen) {
        assert_eq!(record["kind"], KIND, "{record}");
        assert_eq!(record["canon"], "fixed", "{record}");
        assert_eq!(record["traffic"], "original", "{record}");
        assert_eq!(record["pid"], pid, "{record}");
        assert_eq!(record["build"], rdy_daemon::BUILD, "{record}");
        assert_eq!(record["binary_hash"], records.binary.1.as_str(), "{record}");
        assert_eq!(
            record["rss_anon"].is_u64(),
            platform::rss_anon_bytes(std::process::id()).is_some(),
            "{record}"
        );
        assert!(record["capped_cache_bytes"].is_u64(), "{record}");
        let census = census.as_ref();
        assert_eq!(census.is_some(), cfg!(feature = "qa-memory-census"));
        assert_eq!(
            &record["census"],
            census.unwrap_or(&Value::Null),
            "cycle {cycle} landing {landed}"
        );
        if let Some(c) = census {
            assert_eq!(c["pid"], pid);
            assert_eq!(c["settled"], true);
            assert!(!c["owners"].as_array().expect("owners").is_empty());
        }
    }
}

// ---- r7001: the census inside the serving daemon

#[cfg(feature = "qa-memory-census")]
mod census {
    use super::*;
    use rdy_qa::daemon::checkpoint;
    use std::collections::{BTreeMap, BTreeSet};

    /// The landings whose owners the run's output summarises; the records hold every sample.
    const HIGHLIGHTED: [u64; 13] = [0, 1, 5, 6, 7, 8, 9, 10, 40, 100, 200, 300, 400];

    /// Prints, at a highlighted landing, each owner's change since the one before.
    pub(super) fn summarise(c: &Value, landing: u64, previous: &mut BTreeMap<String, (i64, i64)>) {
        if !HIGHLIGHTED.contains(&landing) {
            return;
        }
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
        let pid = s.daemon_pid().expect("a served daemon");
        let dir = tempfile::tempdir().unwrap();
        let mut records = Records::create(dir.path(), "pin", Canon::Growing, Traffic::Original);
        while landed < LANDED {
            n += 1;
            if !cycle(&s, &mut open, n) {
                continue;
            }
            landed += 1;
            let r = observe(&s, pid, n, landed, &mut records);
            // the closure rule's reading is there wherever the allocator's live bytes are
            assert_eq!(
                r.sample.is_some(),
                cfg!(all(target_os = "linux", target_env = "gnu"))
            );
            let c = r.census.expect("the instrumented build's census");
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

    /// r7002: in the daemon that serves the soak's own sequence, at every settled landing after
    /// status: no coverage label has a carried entry beside a current one, and no view with no
    /// change (emptied by its landing, closed or with no ref) carries any. The proposal caches
    /// stay capped, canon grows by five blocks a landing, four proposals stay pending and every
    /// view's ref stays listed.
    #[test]
    fn r7002_served_soak_drops_inactive_coverage_carry() {
        const LANDED: u64 = 10;
        let s = Served::seeded(small);
        ok(&s, &["--json", "suspects"]);
        let (mut open, mut landed, mut n) = (vec![], 0, 0);
        let pid = s.daemon_pid().expect("a served daemon");
        let dir = tempfile::tempdir().unwrap();
        let mut records = Records::create(dir.path(), "pin", Canon::Growing, Traffic::Original);
        while landed < LANDED {
            n += 1;
            if !cycle(&s, &mut open, n) {
                continue;
            }
            landed += 1;
            let c = observe(&s, pid, n, landed, &mut records)
                .census
                .expect("the instrumented build's census");
            for (key, want) in [
                ("coverage_superseded_carry", 0),
                ("coverage_empty_carry", 0),
                ("coverage_closed_carry", 0),
                ("coverage_absent_carry", 0),
                ("canon_blocks", SMALL_BLOCKS + 5 * landed),
                ("pending_proposals", OPEN_VIEWS as u64),
                ("open_views", landed + 5),
                ("open_empty_views", landed + 1),
                ("closed_views", 0),
            ] {
                assert_eq!(count(&c, key), want, "{key} at landing {landed}");
            }
            let edges = &c["coverage_edges"];
            assert_eq!(edges["superseded_labels"], 0, "{landed}: {edges}");
            assert_eq!(edges["inactive_labels"], 0, "{landed}: {edges}");
            let labels = c["coverage_labels"].as_array().expect("coverage labels");
            let of = |carry: &str| -> BTreeSet<&str> {
                labels
                    .iter()
                    .filter(|l| l["carry"] == carry)
                    .map(|l| l["label"].as_str().expect("a label"))
                    .collect()
            };
            let (current, previous) = (of("current"), of("previous"));
            assert!(
                current.is_disjoint(&previous),
                "{landed}: {current:?} {previous:?}"
            );
            for l in labels.iter().filter(|l| l["carry"] == "previous") {
                assert!(
                    matches!(l["status"].as_str(), Some("canon" | "inflight" | "active")),
                    "{landed}: {l}"
                );
            }
            assert!(count(&c, "proposal_lru") <= 4 && count(&c, "landing_lru") <= 4);
            let views = view_names(&s);
            for k in 1..=n {
                assert!(views.contains(&format!("soak-{k}")), "{landed}: {views:?}");
            }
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

    /// r7001: the supplemental sequence, on the growing and on the fixed-size canon, keeps what
    /// the soak's own sequence does not: a landing older than any base an approval reads, and
    /// review targets with their pages on the live site, in a row of their own. The soak's
    /// counts and the two caches' caps are unmoved. The soak's own sequence holds old landings
    /// too (an approval reads its version's base), never that old one, and no site state.
    #[test]
    fn r7001_supplemental_traffic_holds_its_own_owners() {
        const LANDED: u64 = 7;
        for (canon, traffic) in [
            (Canon::Growing, Traffic::Original),
            (Canon::Growing, Traffic::Supplemental),
            (Canon::Fixed, Traffic::Supplemental),
        ] {
            let mut targets = vec![];
            let s = Served::seeded(|project| {
                small(project);
                if canon == Canon::Fixed {
                    targets = fixed_targets(project);
                }
            });
            ok(&s, &["--json", "suspects"]);
            let dir = tempfile::tempdir().unwrap();
            let mut records = Records::create(dir.path(), "pin", canon, traffic);
            let mut seen = vec![];
            let fixed = (canon == Canon::Fixed).then_some(&targets[..]);
            drive(&s, fixed, LANDED, &mut records, |_, landed, c| {
                seen.push((landed, c.expect("a census").clone()));
            });
            let log = ok(&s, &["--json", "log"]);
            let first = log.as_array().unwrap().last().unwrap()["landing"].clone();
            s.stop();
            let what = format!("{canon:?} {traffic:?}");
            let (_, end) = seen.last().expect("samples");
            let held = end["landing_lru"].as_array().expect("the landings held");
            assert_eq!(held.len() as u64, count(end, "landing_lru"), "{what}");
            assert_eq!(
                held.contains(&first),
                traffic == Traffic::Supplemental,
                "{what}: {first} in {held:?}"
            );
            for (landed, c) in &seen {
                if canon == Canon::Growing {
                    growing_shape(c, SMALL_BLOCKS, *landed);
                } else {
                    assert_eq!(count(c, "canon_blocks"), SMALL_BLOCKS + 15, "{what}");
                }
                let site = &c["site"];
                let row = c["owners"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["owner"] == "site_builds")
                    .unwrap_or_else(|| panic!("{what}: no site_builds row"));
                assert!(count(c, "landing_lru") <= 4, "{what}");
                assert!(count(c, "proposal_lru") <= 4, "{what}");
                if traffic == Traffic::Original || *landed == 0 {
                    assert_eq!(site["total"], 0, "{what} at {landed}: {site}");
                    assert_eq!(row["unreconciled_bytes"], 0, "{what}: {row}");
                } else {
                    assert!(site["targets"].as_u64().unwrap() >= 1, "{what}: {site}");
                    assert!(site["total"].as_u64().unwrap() > 0, "{what}: {site}");
                    assert_eq!(row["entries"], site["targets"], "{what}: {row}");
                    assert_eq!(row["unreconciled_bytes"], site["total"], "{what}: {row}");
                    assert_eq!(row["inclusive_bytes"], 0, "{what}: {row}");
                }
            }
        }
    }
}
