//! The sync perf rows, and the generator of their input.
//!
//! D-3PNRK asks for a 500 MB push in at most one minute, from start to end on production. The
//! rows here run on a loopback hub ([`crate::sync_hub`] in its perf mode), so they are reported
//! measurements, not that target:
//!
//! - `sync_push_500mb`: the real CLI pushes the canon of the frozen full dump to an empty hub
//!   repo (zstd put bodies, the known, put and write routes);
//! - `sync_pull_full_history_500mb`: the real CLI clones the same canon from the hub by URL into
//!   an absent directory: no base, no held history, every reachable object fetched, then fsck.
//!
//! The same measurement then records `sync_pull_one_landing` and `sync_pull_no_change` on the
//! same input: pulls of a clone through the library ([`crate::perf::tier_sync_pull_one`]).
//!
//! The input is one frozen dump of a generated store ([`write_inputs`]). The generator uses base
//! APIs only, so its files can be carried into an older build that writes the same history.
//! Perf rows never regenerate it: [`measure`] checks the file against its frozen digest.
use crate::fixtures::{approver, writer};
use crate::perf::Measure;
use crate::sync_hub::{Capture, Home, Hub, PerfStats, REMOTE_PATH, command, command_in};
use rdy_engine::plan::{ItemState, PlanAnswerInput, PlanRow};
use rdy_engine::{Rdy, Scope, pin_clock};
use rdy_model::Hash;
use rdy_model::plan::{PlanAct, PlanKind};
use rdy_store::object_refs::ObjectKey;
use rdy_store::sync_stream::{MAX_EDGES, StreamPurpose};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------------

/// The seed of the generator's ids ("syncperf").
const SEED: u64 = 0x7379_6e63_7065_7266;
/// The pinned clock of the generator, in milliseconds.
const CLOCK_MS: i64 = 1_800_000_000_000;
/// Claims each repeated landing updates, and the dependents of the first one.
pub const EDITED: usize = 20;
pub const DEPENDENTS: usize = 10;
/// The exact size of each edited claim's body.
pub const BODY_BYTES: usize = 2_048;
/// The exact size of each answer's reason.
pub const REASON_BYTES: usize = 128;
/// The log size a frozen input must reach, and the most it may reach.
pub const LOG_LOW: u64 = 500_000_000;
pub const LOG_HIGH: u64 = 516_777_216;
/// The repeated landings the generator may make before it refuses.
pub const MAX_LANDINGS: u64 = 10_000;
/// The most graph edges the canon closure of a frozen input may carry: half of the stream's limit
/// ([`MAX_EDGES`], 1,000,000), so the hub's walk and the receiver's count, which may differ by the
/// links a record repeats, both stay inside it. The writer counts them after the cohorts and
/// refuses at once past this.
pub const EDGE_BUDGET: u64 = 500_000;
const _: () = assert!(EDGE_BUDGET * 2 <= MAX_EDGES);

/// How many times the release input repeats the bulk cohort (see [`PRODUCTION_SHAPE`]). It is
/// chosen from the bench run of this generator's one-time writer at K = 45: log 500,041,466 bytes,
/// 50 repeated landings, 150,089 graph edges, V 44,908 with E/V 0.648, H/V 0.599, C/V 0.384 and
/// restating 0.661, against production's 43,751, 0.643, 0.594, 0.399 and 0.711. The bench read
/// matches the model below; `r6914_probe_counts` reads the curve again.
///
/// The model it comes from (counts on a workstation, bytes and edges, no timing; the bench
/// confirms them). The setup is V 33, 79 graph edges and 100,982 bytes. One cohort adds V 975,
/// E 624, H 576, C 384 and 3,228 graph edges whatever its text, and 10,995,006 bytes at the
/// release text ([`RELEASE_WORDS`]): 11.3 KB a version, as production's 11.2 KB (the earlier text
/// made it 1.47 KB, 1,429,250 bytes a cohort, so 340 cohorts held 1.1 million graph edges, past
/// the stream's limit of 1,000,000: 7.5 times production's versions for its bytes). One repeated
/// landing adds V, E and H 20 each, no C, 95 graph edges and about 101,700 bytes. So the log is
/// 100,982 + 10,995,006 K + 101,700 R bytes (44 more for each cohort after the first: 10,995,050)
/// and the graph edges 79 + 3,228 K + 95 R.
///
/// The stop rule (500,000,000 to 516,777,216 bytes, at least one repeated landing) and the edge
/// budget ([`EDGE_BUDGET`], 500,000) hold together for K = 33 to 46 with at most 1,400 repeated
/// landings; the bytes bind (K = 154 would be the edge budget's own bound). At K = 45: R = 51,
/// V about 43,900 (production's 43,751), 150,184 edges, a log of 500.0 MB. At K = 46 one
/// repeated landing ends the run at 506.0 MB, and K = 47 is refused past the upper bound.
pub const RELEASE_COHORTS: u64 = 45;
/// The largest dump file a measurement reads.
pub const DUMP_FILE_MAX: u64 = 2_147_483_648;
/// Cold repetitions of each row.
pub const RUNS: usize = 5;

/// The row names.
pub const PUSH_OP: &str = "sync_push_500mb";
pub const PULL_OP: &str = "sync_pull_full_history_500mb";
/// Both rows, in report order.
pub const SYNC_OPS: [&str; 2] = [PUSH_OP, PULL_OP];

/// The supplemental target text of the push row (D-3PNRK): never a pass or fail of the loopback.
pub const PUSH_TARGET: &str = "Production push target: at most 60000 ms for client and hub together. This run uses a loopback hub.";

/// The file name of the supplemental report.
pub const REPORT_FILE: &str = "sync-500mb.json";

/// The environment names of the inputs and the report.
pub const ENV_DUMP: &str = "RDY_QA_SYNC_DUMP";
pub const ENV_GENESIS: &str = "RDY_QA_SYNC_GENESIS_DUMP";
pub const ENV_SHA256: &str = "RDY_QA_SYNC_DUMP_SHA256";
pub const ENV_REPORT: &str = "RDY_QA_SYNC_REPORT_DIR";

#[cfg(test)]
const ERR_NEEDS_OUTPUTS: &str =
    "sync perf input generation needs RDY_QA_SYNC_DUMP and RDY_QA_SYNC_GENESIS_DUMP";
const ERR_SAME_PATH: &str = "sync perf input paths must differ";
const ERR_CONFIRMS: &str = "sync perf input needs exactly 10 open confirm items";
const ERR_FROZEN: &str =
    "sync perf needs the frozen full dump; log size must be 500000000 through 516777216 bytes";
const ERR_DIGEST: &str = "sync perf needs RDY_QA_SYNC_DUMP_SHA256 as 64 lowercase hex digits";
const ERR_REPORT_DIR: &str = "sync perf needs RDY_QA_SYNC_REPORT_DIR";
const ERR_REPORT_WRITE: &str = "sync perf could not write sync-500mb.json";

// ---------------------------------------------------------------------------------------------
// The generator
// ---------------------------------------------------------------------------------------------

/// What the generator found in the store it wrote. `landings` counts every landing of canon, the
/// setup landing and the cohort landings included; `repeated_landings` leaves both out and
/// `cohort_landings` counts only the cohorts'. `log_bytes` is the segment files'
/// length; `bytes_by_kind` the physical frame bytes by logical kind (markers and ref updates
/// included); `history_bytes` and `history_records` the batch of the complete reachable canon
/// closure, as a full push would send it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputFacts {
    pub full_sha256: String,
    pub genesis_sha256: String,
    pub landings: u64,
    pub repeated_landings: u64,
    pub cohort_landings: u64,
    pub cohorts: u64,
    pub controls: u64,
    pub log_bytes: u64,
    pub bytes_by_kind: BTreeMap<u8, u64>,
    pub history_bytes: u64,
    pub history_records: u64,
    /// The graph edges the canon closure carries ([`EDGE_BUDGET`] bounds them).
    pub history_edges: u64,
    pub canon: Hash,
}

impl InputFacts {
    /// The facts as the JSON the one-time writer prints.
    pub fn json(&self) -> Value {
        json!({
            "full_sha256": self.full_sha256,
            "genesis_sha256": self.genesis_sha256,
            "landings": self.landings,
            "repeated_landings": self.repeated_landings,
            "cohort_landings": self.cohort_landings,
            "cohorts": self.cohorts,
            "controls": self.controls,
            "log_bytes": self.log_bytes,
            "bytes_by_kind": self.bytes_by_kind,
            "history_bytes": self.history_bytes,
            "history_records": self.history_records,
            "history_edges": self.history_edges,
            "canon": self.canon.to_string(),
        })
    }
}

/// The log size a generator stops in, its landing guard and its cohorts. The release workload uses
/// [`RELEASE_BOUNDS`]; the tests use a tiny range, through a private entry point.
#[derive(Clone, Copy, Debug)]
struct Bounds {
    low: u64,
    high: u64,
    max_landings: u64,
    /// Bulk cohorts of restating text landed before the first repeated landing, so the size
    /// stop cannot end the run short of them; each is a document of its own, made as `shape`
    /// says.
    cohorts: u64,
    shape: Shape,
    /// Drift controls ([`land_control`]) landed before the bulk cohorts, each a document of its
    /// own: the explicit positive control (eight drifts) and negative control. The release input
    /// holds none, so it opens no artificial drift.
    controls: u64,
    /// The most graph edges the canon closure may carry after the cohorts and after the repeated
    /// landings ([`EDGE_BUDGET`]).
    edge_budget: u64,
}

const RELEASE_BOUNDS: Bounds = Bounds {
    low: LOG_LOW,
    high: LOG_HIGH,
    max_landings: MAX_LANDINGS,
    cohorts: RELEASE_COHORTS,
    shape: PRODUCTION_SHAPE,
    controls: 0,
    edge_budget: EDGE_BUDGET,
};

/// What the generator does next after a completed repeated landing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    More,
    Done,
}

/// The stop rule: the first total at or above the lower bound ends the run, and a total past the
/// upper bound refuses; falling short after the last allowed landing refuses too.
fn after_landing(b: &Bounds, repeated: u64, total: u64) -> Result<Step, String> {
    if total >= b.low {
        if total > b.high {
            return Err(format!("sync perf input ended past {} log bytes", b.high));
        }
        return Ok(Step::Done);
    }
    if repeated >= b.max_landings {
        return Err(format!(
            "sync perf input did not reach {} log bytes in {} landings",
            b.low, b.max_landings
        ));
    }
    Ok(Step::More)
}

/// Repeated landings until [`after_landing`] says stop. `land(n)` makes landing `n` (from 1) and
/// returns the log size after it. Returns the number of repeated landings made.
fn run_until_stop(
    b: &Bounds,
    mut land: impl FnMut(u64) -> Result<u64, String>,
) -> Result<u64, String> {
    let mut repeated = 0;
    loop {
        repeated += 1;
        let total = land(repeated)?;
        if after_landing(b, repeated, total)? == Step::Done {
            return Ok(repeated);
        }
    }
}

/// One step of the generator, as it was done: what tests read to pin the shape of the workload.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    /// The setup write: its creates, and the sizes of the edited claims' bodies.
    Setup { creates: usize, bodies: Vec<usize> },
    /// A repeated landing's write: one update body size for each claim updated.
    Write { view: String, bodies: Vec<usize> },
    /// A cohort or control landing's write: the document it is in, the claims it wrote (each
    /// with its block id and its body) and the titles it gave its sections.
    Cohort {
        view: String,
        step: usize,
        doc: String,
        claims: Vec<CohortClaim>,
        titles: Vec<String>,
    },
    /// One `propose`.
    Propose { view: String },
    /// One `answer_plan` call: the answers it carried and their reasons.
    Answer { view: String, reasons: Vec<String> },
    /// One landing.
    Land { view: String },
}

/// `len` bytes of `unit` repeated and cut: the recipe of every body and reason.
fn recipe(landing: u64, key: &str, index: usize, len: usize) -> String {
    let unit = format!("landing={landing:08};{key}={index:02};");
    let mut text = unit.repeat(len / unit.len() + 1);
    text.truncate(len);
    text
}

/// A drop guard of the generator's seeded ids.
struct SeededIds;

impl SeededIds {
    fn new() -> SeededIds {
        rdy_model::seed_ids_for_tests(SEED);
        SeededIds
    }
}

impl Drop for SeededIds {
    fn drop(&mut self) {
        rdy_model::unseed_ids_for_tests();
    }
}

/// The bytes of the segment files under `project`'s store, summed.
fn segment_bytes(project: &Path) -> Result<u64, String> {
    fn walk(dir: &Path, total: &mut u64) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                walk(&path, total)?;
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("seg-") && name.ends_with(".log") {
                *total += entry.metadata()?.len();
            }
        }
        Ok(())
    }
    let mut total = 0;
    let dir = project.join(".rdy").join(rdy_store::layout::STORE_DIR);
    walk(&dir, &mut total).map_err(|e| format!("sync perf could not read the store: {e}"))?;
    Ok(total)
}

/// The lowercase hex SHA256 of the file at `path`, streamed.
fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn rdy_failed(what: &str, e: impl std::fmt::Display) -> String {
    format!("sync perf input: {what}: {e}")
}

/// The ids of the open items of `view`'s plan, which must be exactly ten confirm items, in item
/// order.
fn confirm_items(r: &Rdy, view: &str) -> Result<Vec<String>, String> {
    let reply = r
        .read()
        .view_plan(view)
        .map_err(|e| rdy_failed("read the plan", e))?;
    let mut items = Vec::new();
    for row in reply.items {
        match row {
            PlanRow::Live(i) if i.kind == PlanKind::Confirm && i.state == ItemState::Open => {
                items.push(i.id)
            }
            _ => return Err(ERR_CONFIRMS.to_string()),
        }
    }
    if items.len() != DEPENDENTS {
        return Err(ERR_CONFIRMS.to_string());
    }
    items.sort();
    Ok(items)
}

/// Checks that both outputs are absent, distinct and have an existing parent, before either is
/// written.
fn check_outputs(full: &Path, genesis: &Path) -> Result<(), String> {
    if full == genesis {
        return Err(ERR_SAME_PATH.to_string());
    }
    for path in [full, genesis] {
        if path.symlink_metadata().is_ok() {
            return Err(format!(
                "sync perf input already exists: {}",
                path.display()
            ));
        }
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if !parent.is_dir() {
            return Err(format!(
                "sync perf input parent does not exist: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Writes the frozen inputs of the sync rows: the full dump at `full` and the genesis dump
/// (before the first write) at `genesis`, from one deterministic store of repeated landings that
/// stops at the first log size of 500,000,000 bytes or more. Both paths must be absent and
/// distinct, with existing parents; nothing is overwritten.
pub fn write_inputs(full: &Path, genesis: &Path) -> Result<InputFacts, String> {
    generate(full, genesis, &RELEASE_BOUNDS, |_| {})
}

/// [`write_inputs`] with the size range of `b`, observed by `observe`.
fn generate(
    full: &Path,
    genesis: &Path,
    b: &Bounds,
    mut observe: impl FnMut(Event),
) -> Result<InputFacts, String> {
    check_outputs(full, genesis)?;
    let _ids = SeededIds::new();
    let _clock = pin_clock(CLOCK_MS);
    let (dir, mut r) = crate::fixtures::project();
    // the genesis dump comes before the first write or landing
    r.read()
        .dump(genesis)
        .map_err(|e| rdy_failed("write the genesis dump", e))?;

    let Setup { ids } = land_setup(&mut r, &mut observe)?;

    // the drift controls, then the bulk cohorts, each its own document, before any repeated
    // landing
    for control in 0..b.controls {
        let mut made = ControlIds::default();
        for step in 0..CONTROL_LANDINGS as usize {
            land_control(&mut r, control, step, &mut made, &mut observe)?;
        }
    }
    for cohort in 0..b.cohorts {
        land_cohort(&mut r, cohort, &b.shape, &mut observe)?;
    }

    // the count the stream refuses on, before any repeated landing: a run that cannot end inside
    // the limits stops here, at once, not after the hours its landings take
    check_before_repeats(&r, dir.path(), b)?;

    let repeated = run_until_stop(b, |l| {
        repeated_landing(&mut r, &ids, l, &mut observe)?;
        segment_bytes(dir.path())
    })?;

    let history_edges = {
        let read = r.read();
        let canon = read
            .canon_head()
            .ok_or_else(|| "sync perf input has no canon".to_string())?;
        check_edges(&read, canon, b, "the repeated landings")?.edges
    };
    r.read()
        .dump(full)
        .map_err(|e| rdy_failed("write the full dump", e))?;
    let log = r.log_bytes().map_err(|e| rdy_failed("count the log", e))?;
    let read = r.read();
    let canon = read
        .canon_head()
        .ok_or_else(|| "sync perf input has no canon".to_string())?;
    let (history_records, history_bytes) = history_totals(&read, canon)?;
    drop(read);
    let cohort_landings = b.controls * CONTROL_LANDINGS + b.cohorts * b.shape.landings();
    let facts = InputFacts {
        full_sha256: file_sha256(full).map_err(|e| rdy_failed("digest the full dump", e))?,
        genesis_sha256: file_sha256(genesis)
            .map_err(|e| rdy_failed("digest the genesis dump", e))?,
        landings: 1 + cohort_landings + repeated,
        repeated_landings: repeated,
        cohort_landings,
        cohorts: b.cohorts,
        controls: b.controls,
        log_bytes: segment_bytes(dir.path())?,
        bytes_by_kind: log.by_kind.iter().map(|k| (k.kind, k.bytes)).collect(),
        history_bytes,
        history_records,
        history_edges,
        canon,
    };
    r.close().map_err(|e| rdy_failed("close the project", e))?;
    Ok(facts)
}

/// What the setup landing wrote: the edited claims.
struct Setup {
    ids: Vec<String>,
}

/// The setup: one draft doc, the edited claims, then the dependents of the first one, in one
/// write and one landing.
fn land_setup(r: &mut Rdy, observe: &mut impl FnMut(Event)) -> Result<Setup, String> {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "sync-perf", "title": "Sync performance", "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$e", "parent": "$d", "fields": {"title": "Edited"}}),
    ];
    let mut bodies = Vec::new();
    for i in 0..EDITED {
        let body = recipe(0, "block", i, BODY_BYTES);
        bodies.push(body.len());
        ops.push(json!({"op": "create", "type": "claim", "id": format!("$e{i}"), "parent": "$e", "body": body}));
    }
    ops.push(json!({"op": "create", "type": "section", "id": "$p", "parent": "$d", "fields": {"title": "Dependents"}}));
    for _ in 0..DEPENDENTS {
        ops.push(json!({"op": "create", "type": "claim", "parent": "$p", "body": "This still follows {{$e0}}."}));
    }
    observe(Event::Setup {
        creates: ops.len(),
        bodies,
    });
    let setup_view = "sync-00000000";
    let w = crate::fixtures::write(r, setup_view, Value::Array(ops))
        .map_err(|e| rdy_failed("write the setup", e))?;
    let ids: Vec<String> = (0..EDITED)
        .map(|i| w.created[&format!("$e{i}")].clone())
        .collect();
    crate::fixtures::land(r, setup_view).map_err(|e| rdy_failed("land the setup", e))?;
    observe(Event::Land {
        view: setup_view.to_string(),
    });
    Ok(Setup { ids })
}

/// What a cohort claim is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CohortRole {
    /// A claim whose text is edited, landing after landing.
    Source,
    /// A claim that restates its source's head and never changes.
    Restater,
    /// A claim of words of its own, which restates nothing and is never edited.
    Loner,
    /// A claim that shares a few words with its source and restates nothing (a drift control).
    Control,
}

/// A claim a cohort landing wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CohortClaim {
    id: String,
    /// The source it is (or restates); the pair of a drift control.
    group: usize,
    role: CohortRole,
    body: String,
}

/// What an edit landing of a bulk cohort also creates, beside the edits of every source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Made {
    /// A restater of the next source, in turn.
    Restater,
    /// A claim that restates nothing.
    Loner,
    /// Nothing: a landing that only edits (no shape of the release uses it; the tests' do).
    #[cfg_attr(not(test), allow(dead_code))]
    Nothing,
}

/// The shape of one bulk cohort: one document, its own, that holds all of it.
///
/// Landing 0 writes the document, `sections` sections and `sources` sources (each under a
/// section, in turn). Each of the `edits` landings after it rewrites the tail of every source
/// and retitles every section, and creates what `creates` names for that landing (cyclic, from
/// the first): a restater (of source `n % sources`, in turn, so a source's fan-out is the
/// restaters that fall to it) or a loner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    sources: usize,
    edits: usize,
    creates: &'static [Made],
    sections: usize,
    /// The size of the text the cohort's claims hold.
    words: Words,
}

/// The size of a bulk cohort's texts, in words: a source and its restaters share a head of
/// `head` words, a source's tail (rewritten in each edit) and a restater's own tail are `tail`
/// words, and a loner is `head + tail` words of its own. The words cost the log its bytes (about
/// 12 or 15 bytes a word, in each version of each claim) and add no record or edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Words {
    head: usize,
    tail: usize,
}

impl Shape {
    /// The landings of one cohort.
    const fn landings(&self) -> u64 {
        1 + self.edits as u64
    }

    /// What edit landing `j` (from 1) creates.
    fn made(&self, j: usize) -> Made {
        self.creates[(j - 1) % self.creates.len()]
    }

    /// The restaters and the loners a cohort makes.
    #[cfg(test)]
    fn made_counts(&self) -> (usize, usize) {
        let count = |m: Made| (1..=self.edits).filter(|j| self.made(*j) == m).count();
        (count(Made::Restater), count(Made::Loner))
    }
}

/// The text of the small fixtures and of the generator before the release text grew: 52 head
/// words and 12 tail words, 64 words in all.
const BASE_WORDS: Words = Words { head: 52, tail: 12 };

/// The shape of a release cohort, tuned toward the production census of the 0.68.0 ledger (V
/// 43,751 versions, E 28,136 eligible, H 25,970 edited-source history steps, C 17,455 candidate
/// checks: E/V 0.643, H/V 0.594, C/V 0.399, restating fraction 0.711): 24 sources of 24 edits,
/// 24 restaters (two edit landings in three) and 8 loners, 14 sections retitled in every
/// landing. Per cohort: V 975, E 624, H 576, C 384 (see [`Shape::expected_census`]). Its texts
/// are [`RELEASE_WORDS`] long, so a version weighs about what a production version does.
const PRODUCTION_SHAPE: Shape = Shape {
    sources: 24,
    edits: 24,
    creates: &[Made::Restater, Made::Restater, Made::Loner],
    sections: 14,
    words: RELEASE_WORDS,
};

/// The texts of a release cohort: [`BASE_WORDS`] times 10 (0.68.0's production log is about
/// 490 MB for 43,751 versions, 11 KB each; the base text made a version 1.47 KB). The cohort's
/// versions weigh 1.06 KB more for each 64 words of text.
const RELEASE_WORDS: Words = Words {
    head: 10 * BASE_WORDS.head,
    tail: 10 * BASE_WORDS.tail,
};

/// `count` words, `prefix` then `tag`, numbered from 0: lowercase alphanumeric words that no
/// other passage holds, so passages share a shingle only where the generator makes them.
fn words(prefix: &str, tag: &str, count: usize) -> Vec<String> {
    (0..count)
        .map(|i| format!("{prefix}{tag}w{i:02}"))
        .collect()
}

fn source_head(cohort: u64, source: usize, size: &Words) -> Vec<String> {
    words("h", &format!("{cohort:04}s{source:02}"), size.head)
}

/// Source `source`'s text in version `v`: its head, then a tail no other version holds.
fn source_text(cohort: u64, source: usize, v: usize, size: &Words) -> String {
    let mut text = source_head(cohort, source, size);
    text.extend(words(
        "t",
        &format!("{cohort:04}s{source:02}v{v:02}"),
        size.tail,
    ));
    text.join(" ")
}

/// A restater of `source`, made at edit landing `j`: its head, then a tail of its own. At the
/// base size it shares 50 of its 62 shingles with the source in every version, 67% of their
/// union.
fn restater_text(cohort: u64, source: usize, j: usize, size: &Words) -> String {
    let mut text = source_head(cohort, source, size);
    text.extend(words("y", &format!("{cohort:04}j{j:02}"), size.tail));
    text.join(" ")
}

/// A loner made at edit landing `j`: as many words as a source, all of its own.
fn loner_text(cohort: u64, j: usize, size: &Words) -> String {
    words("n", &format!("{cohort:04}j{j:02}"), size.head + size.tail).join(" ")
}

/// A section's title in version `v`.
fn section_title(cohort: u64, section: usize, v: usize) -> String {
    format!("Part {cohort:04} {section:02} edit {v:02}")
}

/// The block versions of `ids` in canon, in order, from one read.
fn versions_of(r: &Rdy, ids: &[String]) -> Vec<String> {
    let read = r.read();
    let m = read.materialized(&Scope::Canon).expect("canon");
    ids.iter()
        .map(|id| {
            m.version_of(&rdy_model::BlockId::parse(id).expect("block id"))
                .expect("block in canon")
                .to_string()
        })
        .collect()
}

/// The ids of the blocks of one cohort document, once written.
#[derive(Default)]
struct CohortIds {
    doc: String,
    sections: Vec<String>,
    sources: Vec<String>,
    restaters: Vec<String>,
    loners: Vec<String>,
}

/// Bulk cohort `cohort`: its own document, in `shape.landings()` landings (see [`Shape`]). No
/// source is edited away from a text a restater shares: every edit rewrites a tail the restaters
/// do not hold, so the work of drift (a history step for each older text of a source, a
/// candidate check of each restater that holds its head) is done and no drift opens.
fn land_cohort(
    r: &mut Rdy,
    cohort: u64,
    shape: &Shape,
    observe: &mut impl FnMut(Event),
) -> Result<(), String> {
    land_cohort_steps(
        r,
        cohort,
        shape,
        0..shape.edits + 1,
        &mut CohortIds::default(),
        observe,
    )
}

/// The landings `steps` of bulk cohort `cohort` (see [`land_cohort`]); `made` holds what the
/// earlier ones wrote.
fn land_cohort_steps(
    r: &mut Rdy,
    cohort: u64,
    shape: &Shape,
    steps: std::ops::Range<usize>,
    made: &mut CohortIds,
    observe: &mut impl FnMut(Event),
) -> Result<(), String> {
    assert!(shape.sections >= 1 && shape.sources >= 1 && !shape.creates.is_empty());
    assert!(shape.edits < 100 && shape.sources < 100 && shape.sections < 100);
    for step in steps {
        let view = format!("sync-bulk-{cohort:04}-{step:02}");
        let mut ops: Vec<Value> = Vec::new();
        let mut claims: Vec<(usize, CohortRole, String)> = Vec::new();
        let mut titles: Vec<String> = Vec::new();
        if step == 0 {
            ops.push(json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("cohort-{cohort:04}"), "title": format!("Cohort {cohort:04}"), "doc_type": "page"}}));
            for i in 0..shape.sections {
                let title = section_title(cohort, i, 0);
                ops.push(json!({"op": "create", "type": "section", "id": format!("$n{i}"), "parent": "$d", "fields": {"title": title}}));
                titles.push(title);
            }
            for s in 0..shape.sources {
                let text = source_text(cohort, s, 0, &shape.words);
                ops.push(json!({"op": "create", "type": "claim", "id": format!("$s{s}"), "parent": format!("$n{}", s % shape.sections), "body": text}));
                claims.push((s, CohortRole::Source, text));
            }
        } else {
            let section_versions = versions_of(r, &made.sections);
            let source_versions = versions_of(r, &made.sources);
            for (i, (id, base)) in made.sections.iter().zip(section_versions).enumerate() {
                let title = section_title(cohort, i, step);
                ops.push(
                    json!({"op": "update", "id": id, "base": base, "fields": {"title": title}}),
                );
                titles.push(title);
            }
            for (s, (id, base)) in made.sources.iter().zip(source_versions).enumerate() {
                let text = source_text(cohort, s, step, &shape.words);
                ops.push(json!({"op": "update", "id": id, "base": base, "body": text}));
                claims.push((s, CohortRole::Source, text));
            }
            match shape.made(step) {
                Made::Restater => {
                    let s = made.restaters.len() % shape.sources;
                    let text = restater_text(cohort, s, step, &shape.words);
                    let parent = &made.sections[made.restaters.len() % shape.sections];
                    ops.push(json!({"op": "create", "type": "claim", "id": "$m", "parent": parent, "body": text}));
                    claims.push((s, CohortRole::Restater, text));
                }
                Made::Loner => {
                    let text = loner_text(cohort, step, &shape.words);
                    let parent = &made.sections[made.loners.len() % shape.sections];
                    ops.push(json!({"op": "create", "type": "claim", "id": "$m", "parent": parent, "body": text}));
                    claims.push((made.loners.len(), CohortRole::Loner, text));
                }
                Made::Nothing => {}
            }
        }
        let w = crate::fixtures::write(r, &view, Value::Array(ops))
            .map_err(|e| rdy_failed("write a cohort landing", e))?;
        if step == 0 {
            made.doc = w.created["$d"].clone();
            made.sections = (0..shape.sections)
                .map(|i| w.created[&format!("$n{i}")].clone())
                .collect();
            made.sources = (0..shape.sources)
                .map(|s| w.created[&format!("$s{s}")].clone())
                .collect();
        } else {
            match shape.made(step) {
                Made::Restater => made.restaters.push(w.created["$m"].clone()),
                Made::Loner => made.loners.push(w.created["$m"].clone()),
                Made::Nothing => {}
            }
        }
        let claims = claims
            .into_iter()
            .map(|(group, role, body)| CohortClaim {
                id: match role {
                    CohortRole::Source => made.sources[group].clone(),
                    CohortRole::Restater => made.restaters.last().expect("a restater").clone(),
                    _ => made.loners.last().expect("a loner").clone(),
                },
                group,
                role,
                body,
            })
            .collect();
        observe(Event::Cohort {
            view: view.clone(),
            step,
            doc: made.doc.clone(),
            claims,
            titles,
        });
        crate::fixtures::land(r, &view).map_err(|e| rdy_failed("land a cohort landing", e))?;
        observe(Event::Land { view });
    }
    Ok(())
}

// ---- the drift controls: the old cohort, a document of its own ----

/// Disjoint source/restater pairs in one drift control.
pub const CONTROL_PAIRS: usize = 8;
/// Landings of one drift control: the sources, the restaters, then three edits of the sources.
pub const CONTROL_LANDINGS: u64 = 5;
/// Words in each source passage and each restater of a drift control.
pub const CONTROL_WORDS: usize = 64;

/// The ids of the claims of one drift control, once written: indexed by pair.
#[derive(Default)]
struct ControlIds {
    doc: String,
    section: String,
    sources: Vec<String>,
    restaters: Vec<String>,
    controls: Vec<String>,
}

/// The word at place `i` of a passage of `tag` in pair `pair` of control `control`: a lowercase
/// alphanumeric word that no other passage holds, so passages share a shingle only where the
/// generator makes them.
fn control_word(control: u64, pair: usize, tag: char, i: usize) -> String {
    format!("w{control:03}{pair}{tag}{i:02}")
}

/// A passage of [`CONTROL_WORDS`] ordered words: `tag`'s word at each place `i`, except the
/// places `own` names, which take `other`'s word.
fn control_passage(control: u64, pair: usize, tag: char, own: &[usize], other: char) -> String {
    (0..CONTROL_WORDS)
        .map(|i| match own.contains(&i) {
            true => control_word(control, pair, other, i),
            false => control_word(control, pair, tag, i),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Source `pair`'s text in version `v` (0 to 3): each version is a passage of its own, with no
/// shingle in common with another.
fn control_source(control: u64, pair: usize, v: usize) -> String {
    control_passage(control, pair, ['a', 'b', 'c', 'd'][v], &[], 'a')
}

/// Source `pair`'s restater: the first text with three words changed (each change takes three
/// shingles out), so it holds 53 of the source's 62 shingles.
fn control_restater(control: u64, pair: usize) -> String {
    control_passage(control, pair, 'a', &[10, 31, 52], 'r')
}

/// Source `pair`'s near miss: the first 16 words of its first text, then words of its own, so it
/// shares 14 shingles and no more: the negative control.
fn control_near_miss(control: u64, pair: usize) -> String {
    let own: Vec<usize> = (16..CONTROL_WORDS).collect();
    control_passage(control, pair, 'a', &own, 'k')
}

/// Landing `step` of drift control `control`, in a document of its own:
///
/// - step 0 writes the document and each pair's source and near miss;
/// - step 1 writes each pair's restater;
/// - steps 2 to 4 each replace every source's text with a passage that shares nothing with the
///   one before (the restater stays as it was), so each source has four versions in four
///   landings and the restater drifts from it at the first of them: the positive control.
fn land_control(
    r: &mut Rdy,
    control: u64,
    step: usize,
    made: &mut ControlIds,
    observe: &mut impl FnMut(Event),
) -> Result<(), String> {
    let view = format!("sync-control-{control:04}-{step}");
    let mut ops: Vec<Value> = Vec::new();
    let mut bodies: Vec<(usize, CohortRole, String)> = Vec::new();
    match step {
        0 => {
            ops.push(json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("control-{control:04}"), "title": format!("Control {control:04}"), "doc_type": "page"}}));
            ops.push(json!({"op": "create", "type": "section", "id": "$c", "parent": "$d", "fields": {"title": format!("Control {control:03}")}}));
            for pair in 0..CONTROL_PAIRS {
                let (source, near) = (
                    control_source(control, pair, 0),
                    control_near_miss(control, pair),
                );
                ops.push(json!({"op": "create", "type": "claim", "id": format!("$s{pair}"), "parent": "$c", "body": source}));
                ops.push(json!({"op": "create", "type": "claim", "id": format!("$k{pair}"), "parent": "$c", "body": near}));
                bodies.push((pair, CohortRole::Source, source));
                bodies.push((pair, CohortRole::Control, near));
            }
        }
        1 => {
            for pair in 0..CONTROL_PAIRS {
                let text = control_restater(control, pair);
                ops.push(json!({"op": "create", "type": "claim", "id": format!("$r{pair}"), "parent": made.section, "body": text}));
                bodies.push((pair, CohortRole::Restater, text));
            }
        }
        2..=4 => {
            let bases = versions_of(r, &made.sources);
            for (pair, (id, base)) in made.sources.iter().zip(&bases).enumerate() {
                let text = control_source(control, pair, step - 1);
                ops.push(json!({"op": "update", "id": id, "base": base, "body": text}));
                bodies.push((pair, CohortRole::Source, text));
            }
        }
        _ => return Err(format!("sync perf input has no control step {step}")),
    }
    let w = crate::fixtures::write(r, &view, Value::Array(ops))
        .map_err(|e| rdy_failed("write a control landing", e))?;
    if step == 0 {
        made.doc = w.created["$d"].clone();
        made.section = w.created["$c"].clone();
        made.sources = (0..CONTROL_PAIRS)
            .map(|p| w.created[&format!("$s{p}")].clone())
            .collect();
        made.controls = (0..CONTROL_PAIRS)
            .map(|p| w.created[&format!("$k{p}")].clone())
            .collect();
    }
    if step == 1 {
        made.restaters = (0..CONTROL_PAIRS)
            .map(|p| w.created[&format!("$r{p}")].clone())
            .collect();
    }
    let claims = bodies
        .into_iter()
        .map(|(group, role, body)| CohortClaim {
            id: match role {
                CohortRole::Source => made.sources[group].clone(),
                CohortRole::Restater => made.restaters[group].clone(),
                _ => made.controls[group].clone(),
            },
            group,
            role,
            body,
        })
        .collect();
    observe(Event::Cohort {
        view: view.clone(),
        step,
        doc: made.doc.clone(),
        claims,
        titles: vec![],
    });
    crate::fixtures::land(r, &view).map_err(|e| rdy_failed("land a control landing", e))?;
    observe(Event::Land { view });
    Ok(())
}

/// One repeated landing `l`: 20 updates in one write, one proposal, ten answers (one version
/// each) and the landing. Returns the proposal's version.
fn repeated_landing(
    r: &mut Rdy,
    ids: &[String],
    l: u64,
    observe: &mut impl FnMut(Event),
) -> Result<String, String> {
    let view = format!("sync-{l:08}");
    let mut bodies = Vec::new();
    let ops: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let body = recipe(l, "block", i, BODY_BYTES);
            bodies.push(body.len());
            let base = crate::fixtures::version_of(r, &Scope::Canon, id);
            json!({"op": "update", "id": id, "base": base, "body": body})
        })
        .collect();
    observe(Event::Write {
        view: view.clone(),
        bodies,
    });
    crate::fixtures::write(r, &view, Value::Array(ops))
        .map_err(|e| rdy_failed("write a landing", e))?;
    let items = confirm_items(r, &view)?;
    let summary = crate::intake::summary_for(r, &view);
    observe(Event::Propose { view: view.clone() });
    let p = r
        .propose(&writer(), &view, &view, summary)
        .map_err(|e| rdy_failed("propose", e))?;
    for (i, item) in items.into_iter().enumerate() {
        let reason = recipe(l, "answer", i, REASON_BYTES);
        observe(Event::Answer {
            view: view.clone(),
            reasons: vec![reason.clone()],
        });
        r.answer_plan(
            &writer(),
            &view,
            &[PlanAnswerInput {
                item,
                act: PlanAct::Confirm,
                reason: Some(reason),
            }],
        )
        .map_err(|e| rdy_failed("answer the plan", e))?;
    }
    crate::intake::confirm_before_landing(r, &approver(), &p);
    r.land(&approver(), &p.id)
        .map_err(|e| rdy_failed("land", e))?;
    observe(Event::Land { view });
    Ok(p.id)
}

/// The records and bytes of the complete reachable canon closure of `canon`, as one full batch.
fn history_totals(read: &rdy_engine::ReadState, canon: Hash) -> Result<(u64, u64), String> {
    let report = rdy_engine::stream_export::write_history(
        read,
        StreamPurpose::CanonHistory,
        canon,
        None,
        &BTreeSet::new(),
        std::io::sink(),
    )
    .map_err(|e| rdy_failed("count the canon history", e))?;
    Ok((report.records, report.bytes))
}

/// The reachable canon closure of `canon`, as its keys.
fn history_keys(read: &rdy_engine::ReadState, canon: Hash) -> Result<BTreeSet<ObjectKey>, String> {
    let found = rdy_store::closure::history_closure_before(
        read.reader(),
        StreamPurpose::CanonHistory,
        canon,
        &BTreeSet::new(),
        None,
        read.seq(),
    )
    .map_err(|e| rdy_failed("walk the canon history", e))?;
    Ok(found.records.into_iter().collect())
}

/// What the canon history of a store holds, as a sender's walk counts it: the records, the
/// block versions among them, and the dependency edges the records carry (each distinct link and
/// removal proof of each record), the number the stream's 1,000,000-edge limit ([`MAX_EDGES`])
/// bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HistoryCount {
    records: u64,
    versions: u64,
    edges: u64,
}

/// [`HistoryCount`] of the canon history `canon` of `read`. The walk refuses a history past the
/// stream's limits, so a history over [`MAX_EDGES`] is the walk's own refusal, in the error.
fn history_count(read: &rdy_engine::ReadState, canon: Hash) -> Result<HistoryCount, String> {
    let found = rdy_store::closure::prepared_history_closure_before(
        read.reader(),
        StreamPurpose::CanonHistory,
        canon,
        &BTreeSet::new(),
        None,
        read.seq(),
    )
    .map_err(|e| rdy_failed("count the canon history's graph edges", e))?;
    let mut count = HistoryCount {
        records: 0,
        versions: 0,
        edges: 0,
    };
    for record in &found.records {
        count.records += 1;
        count.versions += u64::from(record.key.kind == rdy_store::kinds::BLOCK);
        count.edges += record.refs.len() as u64 + u64::from(record.proof.is_some());
    }
    Ok(count)
}

/// Refuses when the canon history of `read` carries more graph edges than `b` allows, naming the
/// edges counted. `when` says where in the run the count was taken. A history past the stream's
/// own limit is refused by the walk that counts it, and the refusal is returned with the budget.
fn check_edges(
    read: &rdy_engine::ReadState,
    canon: Hash,
    b: &Bounds,
    when: &str,
) -> Result<HistoryCount, String> {
    let count = history_count(read, canon).map_err(|e| {
        format!(
            "{e} (counted after {when}; the stream limit is {MAX_EDGES} graph edges and this input's budget {})",
            b.edge_budget
        )
    })?;
    if count.edges > b.edge_budget {
        return Err(format!(
            "sync perf input: the canon history holds {} graph edges after {when}, past the budget of {} (the stream limit is {MAX_EDGES}); use fewer cohorts",
            count.edges, b.edge_budget
        ));
    }
    Ok(count)
}

/// What the writer checks once the cohorts are landed and before the first repeated landing: the
/// graph edges of the canon history ([`check_edges`]), and that the log has not passed the upper
/// bound already (no repeated landing could bring it back).
fn check_before_repeats(r: &Rdy, project: &Path, b: &Bounds) -> Result<(), String> {
    let read = r.read();
    let canon = read
        .canon_head()
        .ok_or_else(|| "sync perf input has no canon".to_string())?;
    check_edges(&read, canon, b, "the cohorts")?;
    drop(read);
    let total = segment_bytes(project)?;
    if total > b.high {
        return Err(format!(
            "sync perf input ended past {} log bytes with its cohorts alone ({total})",
            b.high
        ));
    }
    Ok(())
}

/// Reads the output paths of the one-time writer from `env` and writes the inputs.
#[cfg(test)]
fn write_inputs_from(env: &dyn Fn(&str) -> Option<String>) -> Result<InputFacts, String> {
    let (Some(full), Some(genesis)) = (env(ENV_DUMP), env(ENV_GENESIS)) else {
        return Err(ERR_NEEDS_OUTPUTS.to_string());
    };
    if full.is_empty() || genesis.is_empty() {
        return Err(ERR_NEEDS_OUTPUTS.to_string());
    }
    write_inputs(Path::new(&full), Path::new(&genesis))
}

// ---------------------------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------------------------

/// What a measurement reads from its environment.
#[derive(Clone, Debug)]
struct Config {
    dump: PathBuf,
    sha256: String,
    report_dir: PathBuf,
}

impl Config {
    fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Config, String> {
        let dump = env(ENV_DUMP)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| ERR_FROZEN.to_string())?;
        let sha256 = env(ENV_SHA256)
            .filter(|v| v.len() == 64 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .ok_or_else(|| ERR_DIGEST.to_string())?;
        let report_dir = env(ENV_REPORT)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| ERR_REPORT_DIR.to_string())?;
        Ok(Config {
            dump: PathBuf::from(dump),
            sha256,
            report_dir: PathBuf::from(report_dir),
        })
    }
}

/// The limits a measurement checks its input against. The release limits are [`Limits::RELEASE`];
/// the tests use a tiny file and log range, through a private entry point.
#[derive(Clone, Copy, Debug)]
struct Limits {
    file_max: u64,
    log_low: u64,
    log_high: u64,
}

impl Limits {
    const RELEASE: Limits = Limits {
        file_max: DUMP_FILE_MAX,
        log_low: LOG_LOW,
        log_high: LOG_HIGH,
    };
}

/// Checks the frozen file before anything reads it into a store: it is readable, no larger than
/// `file_max`, and its digest is the frozen one.
fn check_file(cfg: &Config, limits: &Limits) -> Result<(), String> {
    let meta = std::fs::metadata(&cfg.dump).map_err(|_| ERR_FROZEN.to_string())?;
    if !meta.is_file() || meta.len() > limits.file_max {
        return Err(ERR_FROZEN.to_string());
    }
    let digest = file_sha256(&cfg.dump).map_err(|_| ERR_FROZEN.to_string())?;
    if digest != cfg.sha256 {
        return Err(ERR_FROZEN.to_string());
    }
    Ok(())
}

/// What the loaded input holds: the facts every run checks its hub and its clone against.
struct Input {
    canon: Hash,
    repo_id: String,
    keys: BTreeSet<ObjectKey>,
    log_bytes: u64,
    history_bytes: u64,
    history_records: u64,
}

/// A copy of `from`, file by file.
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("sync perf could not prepare a copy: {e}");
    std::fs::create_dir_all(to).map_err(failed)?;
    for entry in std::fs::read_dir(from).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let target = to.join(entry.file_name());
        if entry.file_type().map_err(failed)?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target).map_err(failed)?;
        }
    }
    Ok(())
}

/// Loads the frozen dump into `base` and reads what the runs check against. The log size must be
/// within the limits.
fn load_input(cfg: &Config, limits: &Limits, base: &Path) -> Result<Input, String> {
    std::fs::create_dir_all(base).map_err(|_| ERR_FROZEN.to_string())?;
    rdy_engine::load::load(&cfg.dump, base).map_err(|_| ERR_FROZEN.to_string())?;
    let log_bytes = segment_bytes(base)?;
    if log_bytes < limits.log_low || log_bytes > limits.log_high {
        return Err(ERR_FROZEN.to_string());
    }
    let r = Rdy::open(base).map_err(|_| ERR_FROZEN.to_string())?;
    let read = r.read();
    let canon = read.canon_head().ok_or_else(|| ERR_FROZEN.to_string())?;
    let repo_id = read
        .repo_id()
        .map_err(|_| ERR_FROZEN.to_string())?
        .to_string();
    let keys = history_keys(&read, canon)?;
    let (history_records, history_bytes) = history_totals(&read, canon)?;
    drop(read);
    r.close().map_err(|_| ERR_FROZEN.to_string())?;
    Ok(Input {
        canon,
        repo_id,
        keys,
        log_bytes,
        history_bytes,
        history_records,
    })
}

/// What one repetition counted at the hub, and how long the client took.
#[derive(Clone, Debug)]
struct Sample {
    elapsed_ms: f64,
    stats: PerfStats,
    /// Keys a clone asked for again after a split (0 for a push).
    repeated_keys: u64,
}

/// The one thing a sampler is given to time: a real CLI invocation.
type Run<'a> = &'a mut dyn FnMut() -> Result<(), String>;

/// Times `run` and returns its milliseconds; the injected samplers of the tests return what they
/// like, after running it.
type Sampler<'a> = &'a mut dyn FnMut(Run<'_>) -> Result<f64, String>;

/// The wall-clock sampler of the measurement.
fn clock(run: Run<'_>) -> Result<f64, String> {
    let started = Instant::now();
    run()?;
    Ok(started.elapsed().as_secs_f64() * 1000.0)
}

/// The hang guard of one CLI invocation, never a speed check.
const HANG_GUARD: Duration = Duration::from_secs(3600);

/// Runs the command and checks that it succeeded, saying nothing of its output.
fn run_cli(cmd: &mut std::process::Command, what: &str) -> Result<(), String> {
    let out = crate::fixtures::output_within(cmd, HANG_GUARD)
        .map_err(|_| format!("sync perf: {what} did not finish"))?;
    if !out.status.success() {
        return Err(format!("sync perf: {what} failed"));
    }
    Ok(())
}

/// Stops the project's daemon, if one runs.
fn stop_daemon(project: &Path, home: &Home) {
    let _ = command(project, home, &["serve", "--stop"]).output();
}

/// A project directory that stops its daemon when it goes.
struct Client<'a> {
    dir: tempfile::TempDir,
    home: &'a Home,
}

impl Client<'_> {
    fn project(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }
}

impl Drop for Client<'_> {
    fn drop(&mut self) {
        stop_daemon(self.dir.path(), self.home);
    }
}

/// One push repetition: a copy of the loaded input, an empty hub repo and a person signed in
/// there, prepared outside the timer; the push is the timed run.
fn push_once(
    base: &Path,
    input: &Input,
    cfg: &Config,
    limits: &Limits,
    sample: Sampler<'_>,
) -> Result<Sample, String> {
    // the frozen file is the same file, checked outside the timer
    check_file(cfg, limits)?;
    let hub = Hub::start_with(Capture::Perf);
    let home = Home::new(&hub);
    home.signed_in(hub.origin());
    let client = Client {
        dir: crate::daemon::short_tempdir(),
        home: &home,
    };
    copy_tree(base, &client.project())?;
    crate::sync_hub::add_share_remote(
        &client.project(),
        &home,
        &format!("{}{REMOTE_PATH}", hub.origin()),
    )
    .map_err(|_| "sync perf could not prepare a remote".to_string())?;
    stop_daemon(&client.project(), &home);
    let elapsed_ms = sample(&mut || {
        run_cli(
            &mut command(&client.project(), &home, &["--json", "push"]),
            "the push",
        )
    })?;
    stop_daemon(&client.project(), &home);
    // after the timer: the hub holds canon and the whole reachable history, sent as zstd
    let stats = hub.perf()?;
    if hub.canon() != Some(input.canon.to_string()) {
        return Err("sync perf: the hub does not hold the pushed canon".to_string());
    }
    let held = hub.shared.repo.lock().unwrap().held.clone();
    if held != input.keys {
        return Err("sync perf: the hub's objects are not the canon history".to_string());
    }
    if stats.write_requests != 1 || stats.put_requests == 0 {
        return Err("sync perf: the push did not use the put and write routes".to_string());
    }
    hub.finish();
    Ok(Sample {
        elapsed_ms,
        stats,
        repeated_keys: 0,
    })
}

/// One clone repetition: a hub that serves the input, an absent target and a person signed in;
/// the URL clone is the timed run.
fn pull_once(
    served: &std::sync::Arc<rdy_engine::ReadState>,
    input: &Input,
    cfg: &Config,
    limits: &Limits,
    sample: Sampler<'_>,
) -> Result<Sample, String> {
    check_file(cfg, limits)?;
    let hub = Hub::start_with(Capture::Perf);
    hub.serve(std::sync::Arc::clone(served));
    hub.set_canon(Some(input.canon), Some(input.repo_id.clone()));
    let home = Home::new(&hub);
    home.signed_in(hub.origin());
    let parent = crate::daemon::short_tempdir();
    let target = parent.path().join("clone");
    let url = format!("{}{REMOTE_PATH}", hub.origin());
    let target_arg = target.to_string_lossy().into_owned();
    let elapsed_ms = sample(&mut || {
        run_cli(
            &mut command_in(
                parent.path(),
                &home,
                &["--json", "clone", &url, &target_arg],
            ),
            "the clone",
        )
    })?;
    stop_daemon(&target, &home);
    let stats = hub.perf()?;
    // the fetch had no base and no held history, and the clone holds the whole canon history
    if stats.known_with_base != 0 {
        return Err("sync perf: the clone named a base".to_string());
    }
    let clone = Rdy::open(&target).map_err(|_| "sync perf: the clone does not open".to_string())?;
    let read = clone.read();
    let canon_held = read.canon_head() == Some(input.canon);
    let held = history_keys(&read, input.canon)?;
    drop(read);
    clone
        .close()
        .map_err(|_| "sync perf: the clone does not close".to_string())?;
    if !canon_held {
        return Err(ERR_CLONE_HISTORY.to_string());
    }
    let work = check_clone_history(&held, &input.keys, stats.get_keys)?;
    hub.finish();
    Ok(Sample {
        elapsed_ms,
        stats,
        repeated_keys: work.repeated,
    })
}

const ERR_CLONE_HISTORY: &str = "sync perf: the clone's canon history is not the served one";
const ERR_CLONE_FETCH: &str = "sync perf: the clone did not fetch every reachable object";

/// What a clone's fetch asked for: the distinct keys of the history it holds, every key it
/// requested in all (a group that came back over the hub's cap is split and its halves are asked
/// for again) and the requests past the first of a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CloneWork {
    distinct: u64,
    requested: u64,
    repeated: u64,
}

/// The clone row's completeness proof. The history the clone holds must be exactly the one the
/// input served: a key missing or a key extra refuses. That set is the proof; the number of keys
/// requested is work accounting, because a split re-asks the keys of its halves. A clone with no
/// held history asked for each of its keys at least once, so fewer keys requested than held
/// refuses; more are the re-asks, counted in [`CloneWork::repeated`].
fn check_clone_history(
    held: &BTreeSet<ObjectKey>,
    expected: &BTreeSet<ObjectKey>,
    requested: u64,
) -> Result<CloneWork, String> {
    if held != expected {
        return Err(ERR_CLONE_HISTORY.to_string());
    }
    let distinct = held.len() as u64;
    if requested < distinct {
        return Err(ERR_CLONE_FETCH.to_string());
    }
    Ok(CloneWork {
        distinct,
        requested,
        repeated: requested - distinct,
    })
}

/// The row of `samples`: median and p95 of the sorted times, as the other perf rows read them.
fn summarize(op: &str, samples: &[Sample]) -> Measure {
    let mut t: Vec<f64> = samples.iter().map(|s| s.elapsed_ms).collect();
    t.sort_by(|a, b| a.total_cmp(b));
    Measure {
        op: op.to_string(),
        median_ms: t[t.len() / 2],
        p95_ms: t[((t.len() * 95) / 100).min(t.len() - 1)],
        runs: t.len(),
    }
}

/// One run of the supplemental report.
#[derive(Serialize)]
struct RunRow {
    op: &'static str,
    run: usize,
    elapsed_ms: f64,
    raw_object_bytes: u64,
    wire_object_bytes: u64,
    put_requests: u64,
    get_requests: u64,
    write_requests: u64,
    server_elapsed_ms: f64,
    get_keys: u64,
    repeated_keys: u64,
}

/// `sync-500mb.json`: the facts of the input and every run, in this order.
#[derive(Serialize)]
struct Report {
    source_sha256: String,
    rdy: String,
    target: String,
    log_bytes: u64,
    history_bytes: u64,
    history_records: u64,
    runs: Vec<RunRow>,
}

/// Writes the report to `dir` through a temporary file and a rename.
fn write_report(dir: &Path, report: &Report) -> Result<(), String> {
    let failed = || ERR_REPORT_WRITE.to_string();
    std::fs::create_dir_all(dir).map_err(|_| failed())?;
    let bytes = serde_json::to_vec_pretty(report).map_err(|_| failed())?;
    let tmp = dir.join(format!("{REPORT_FILE}.tmp"));
    let mut file = std::fs::File::create(&tmp).map_err(|_| failed())?;
    file.write_all(&bytes).map_err(|_| failed())?;
    file.write_all(b"\n").map_err(|_| failed())?;
    file.sync_all().map_err(|_| failed())?;
    drop(file);
    std::fs::rename(&tmp, dir.join(REPORT_FILE)).map_err(|_| failed())
}

/// Checks the three variables [`measure`] reads, so a bad or missing one is known before a long
/// run starts. It reads no file.
pub fn check_config() -> Result<(), String> {
    Config::from_env(&|k| std::env::var(k).ok()).map(drop)
}

/// The two sync rows, five cold repetitions each, then the two one-landing pull rows, five runs
/// each, all on the frozen full dump named by `RDY_QA_SYNC_DUMP` and `RDY_QA_SYNC_DUMP_SHA256`;
/// the supplemental report of the first two goes to `RDY_QA_SYNC_REPORT_DIR`. A missing or wrong
/// input is an error, never a skipped row.
pub fn measure() -> Result<Vec<Measure>, String> {
    measure_from(&|k| std::env::var(k).ok())
}

/// [`measure`] on the environment `env`: the release limits, five runs, the wall clock.
fn measure_from(env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<Measure>, String> {
    let cfg = Config::from_env(env)?;
    let mut rows = measure_rows(&cfg, &Limits::RELEASE, RUNS, &mut clock)?;
    pull_one_rows(&cfg, RUNS, &mut rows)?;
    Ok(rows)
}

/// The two one-landing pull rows ([`crate::perf::tier_sync_pull_one`]) on the frozen dump of
/// `cfg`, which [`measure_rows`] has checked whole: file size, digest and log size. The digest
/// is checked again here, before the probe reads the file, so it is still that file.
fn pull_one_rows(cfg: &Config, runs: usize, rows: &mut Vec<Measure>) -> Result<(), String> {
    if file_sha256(&cfg.dump).map_err(|_| ERR_FROZEN.to_string())? != cfg.sha256 {
        return Err(ERR_FROZEN.to_string());
    }
    crate::perf::tier_sync_pull_one(rows, &cfg.dump, runs)
}

/// [`measure`] on `cfg`, with `runs` repetitions and the sampler `sample`.
fn measure_rows(
    cfg: &Config,
    limits: &Limits,
    runs: usize,
    sample: Sampler<'_>,
) -> Result<Vec<Measure>, String> {
    check_file(cfg, limits)?;
    let work =
        tempfile::tempdir().map_err(|_| "sync perf could not make a directory".to_string())?;
    let base = work.path().join("base");
    let input = load_input(cfg, limits, &base)?;

    let mut rows = Vec::new();
    let mut report_runs = Vec::new();
    let mut take = |op: &'static str, samples: &[Sample], rows: &mut Vec<Measure>| {
        rows.push(summarize(op, samples));
        for (i, s) in samples.iter().enumerate() {
            report_runs.push(RunRow {
                op,
                run: i + 1,
                elapsed_ms: s.elapsed_ms,
                raw_object_bytes: s.stats.raw_object_bytes,
                wire_object_bytes: s.stats.wire_object_bytes,
                put_requests: s.stats.put_requests,
                get_requests: s.stats.get_requests,
                write_requests: s.stats.write_requests,
                server_elapsed_ms: s.stats.server_elapsed.as_secs_f64() * 1000.0,
                get_keys: s.stats.get_keys,
                repeated_keys: s.repeated_keys,
            });
        }
    };

    let mut pushes = Vec::new();
    for _ in 0..runs {
        pushes.push(push_once(&base, &input, cfg, limits, sample)?);
    }
    take(PUSH_OP, &pushes, &mut rows);

    // the hub serves the loaded project itself; it is opened once and only read
    let served = Rdy::open(&base).map_err(|_| ERR_FROZEN.to_string())?;
    let read = served.read();
    let mut pulls = Vec::new();
    for _ in 0..runs {
        pulls.push(pull_once(&read, &input, cfg, limits, sample)?);
    }
    drop(read);
    served
        .close()
        .map_err(|_| "sync perf could not close the input".to_string())?;
    take(PULL_OP, &pulls, &mut rows);

    write_report(
        &cfg.report_dir,
        &Report {
            source_sha256: cfg.sha256.clone(),
            rdy: rdy_engine::render_inputs::RDY_VERSION.to_string(),
            target: PUSH_TARGET.to_string(),
            log_bytes: input.log_bytes,
            history_bytes: input.history_bytes,
            history_records: input.history_records,
            runs: report_runs,
        },
    )?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perf::{Mode, Status, TargetClass, compare, target_class};
    use crate::sync_hub::{PERF_ENTRIES, PERF_OVERFLOW, Proj, SYNC_BASE};
    use std::net::TcpStream;
    use std::sync::{Arc, OnceLock};

    /// The size range of the tiny inputs of these tests: the setup and one or two landings.
    const TINY: Bounds = Bounds {
        low: 300_000,
        high: 4_000_000,
        max_landings: 20,
        cohorts: 1,
        shape: SMALL_SHAPE,
        controls: 1,
        edge_budget: EDGE_BUDGET,
    };

    /// A small bulk cohort: three sources of four edits, restaters in three landings of four
    /// (the fourth makes a loner) and two sections.
    const SMALL_SHAPE: Shape = Shape {
        sources: 3,
        edits: 4,
        creates: &[Made::Restater, Made::Restater, Made::Loner, Made::Restater],
        sections: 2,
        words: BASE_WORDS,
    };

    /// One tiny generated input, made once: its dump, genesis dump and facts.
    struct Tiny {
        _dir: tempfile::TempDir,
        full: PathBuf,
        genesis: PathBuf,
        facts: InputFacts,
        events: Vec<Event>,
    }

    fn tiny() -> &'static Tiny {
        static TINY_INPUT: OnceLock<Tiny> = OnceLock::new();
        TINY_INPUT.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let (full, genesis) = (
                dir.path().join("full.rdydump"),
                dir.path().join("g.rdydump"),
            );
            let mut events = Vec::new();
            let facts = generate(&full, &genesis, &TINY, |e| events.push(e)).expect("tiny input");
            Tiny {
                _dir: dir,
                full,
                genesis,
                facts,
                events,
            }
        })
    }

    /// r5905: the generator has one fixed shape and one stop rule. It runs twice to the same
    /// bytes. Each repeated landing is one write of 20 updates of 2,048 bytes, one proposal, ten
    /// answers (one plan version each, 128-byte reasons) and one landing; the stop rule is a
    /// byte source of its own, so the bounds are checked without a large store.
    #[test]
    fn r5905_generator_has_fixed_shape_and_stop() {
        let first = tiny();
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("f"), dir.path().join("g"));
        let mut events = Vec::new();
        let again = generate(&full, &genesis, &TINY, |e| events.push(e)).expect("a second run");
        assert_eq!(first.facts, again, "the facts repeat");
        assert_eq!(first.events, events, "the steps repeat");
        assert_eq!(
            std::fs::read(&first.full).unwrap(),
            std::fs::read(&full).unwrap()
        );
        assert_eq!(
            std::fs::read(&first.genesis).unwrap(),
            std::fs::read(&genesis).unwrap()
        );
        assert_eq!(first.facts.full_sha256, file_sha256(&first.full).unwrap());
        assert_eq!(
            first.facts.genesis_sha256,
            file_sha256(&first.genesis).unwrap()
        );
        for digest in [&first.facts.full_sha256, &first.facts.genesis_sha256] {
            assert_eq!(digest.len(), 64);
            assert!(
                digest
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            );
        }

        // the setup: 33 creates (doc, two sections, 20 edited claims, 10 dependents), bodies of 2,048
        let facts = &first.facts;
        let events = &first.events;
        assert_eq!(
            events[0],
            Event::Setup {
                creates: 3 + EDITED + DEPENDENTS,
                bodies: vec![BODY_BYTES; EDITED]
            }
        );
        assert_eq!(
            events[1],
            Event::Land {
                view: "sync-00000000".into()
            }
        );
        // each repeated landing: write, propose, ten answers, land
        assert!(facts.repeated_landings >= 1);
        assert_eq!(
            facts.landings,
            1 + facts.cohort_landings + facts.repeated_landings
        );
        // each cohort landing is one cohort write and one landing, between the setup and the
        // first repeated landing
        let cohort_events = 2 * facts.cohort_landings;
        assert_eq!(
            events.len() as u64,
            2 + cohort_events + 13 * facts.repeated_landings
        );
        for l in 1..=facts.repeated_landings {
            let view = format!("sync-{l:08}");
            let at = (2 + cohort_events + 13 * (l - 1)) as usize;
            assert_eq!(
                events[at],
                Event::Write {
                    view: view.clone(),
                    bodies: vec![BODY_BYTES; EDITED]
                }
            );
            assert_eq!(events[at + 1], Event::Propose { view: view.clone() });
            let mut reasons = BTreeSet::new();
            for i in 0..DEPENDENTS {
                let Event::Answer {
                    view: v,
                    reasons: r,
                } = &events[at + 2 + i]
                else {
                    panic!("answer {i} of {view}: {:?}", events[at + 2 + i]);
                };
                assert_eq!((v, r.len()), (&view, 1), "one answer in each call");
                assert_eq!(r[0].len(), REASON_BYTES);
                assert!(r[0].starts_with(&format!("landing={l:08};answer={i:02};")));
                reasons.insert(r[0].clone());
            }
            assert_eq!(reasons.len(), DEPENDENTS, "ten distinct answers");
            assert_eq!(events[at + 12], Event::Land { view });
        }
        let bodies: BTreeSet<String> = (0..EDITED)
            .map(|i| recipe(7, "block", i, BODY_BYTES))
            .collect();
        assert_eq!(bodies.len(), EDITED);
        assert!(bodies.iter().all(|b| b.len() == BODY_BYTES && b.is_ascii()));
        assert!(
            recipe(7, "block", 3, BODY_BYTES).starts_with("landing=00000007;block=03;landing=")
        );

        // the store holds what the steps did: that many landings; the last one sealed ten items
        assert!(facts.log_bytes >= TINY.low && facts.log_bytes <= TINY.high);
        assert!(facts.history_records > 0 && facts.history_bytes > 0);
        let load_dir = tempfile::tempdir().unwrap();
        let project = load_dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        let loaded = rdy_engine::load::load(&first.full, &project).expect("load the full dump");
        assert_eq!(loaded.landings as u64, facts.landings);
        let r = Rdy::open(&project).unwrap();
        assert_eq!(r.read().canon_head(), Some(facts.canon));
        let q = rdy_engine::plan::PlanQuery {
            landing: Some(facts.canon.to_string()),
            max_tokens: Some(rdy_engine::plan::PLAN_MAX_TOKENS),
            ..Default::default()
        };
        let sealed = r.read().change_plan(&q, "main").expect("the sealed plan");
        let items = sealed
            .items
            .iter()
            .filter(|row| matches!(row, PlanRow::Sealed(_)))
            .count();
        assert_eq!(
            items, DEPENDENTS,
            "the last landing sealed its ten confirm items"
        );
        r.close().unwrap();

        // the stop rule, on a counting byte source: the first total at or above the lower bound
        let b = Bounds {
            low: 100,
            high: 150,
            max_landings: 10,
            cohorts: 0,
            shape: SMALL_SHAPE,
            controls: 0,
            edge_budget: EDGE_BUDGET,
        };
        let mut calls = 0;
        let n = run_until_stop(&b, |n| {
            calls += 1;
            Ok(n * 40)
        });
        assert_eq!(
            (n, calls),
            (Ok(3), 3),
            "stops after the first landing at the target"
        );
        for (total, ok) in [(100, true), (150, true), (151, false)] {
            let n = run_until_stop(&b, |_| Ok(total));
            assert_eq!(n.is_ok(), ok, "{total}");
        }
        let mut calls = 0;
        let n = run_until_stop(&b, |n| {
            calls += 1;
            Ok(n * 80)
        });
        assert_eq!(
            n,
            Err("sync perf input ended past 150 log bytes".to_string())
        );
        assert_eq!(
            calls, 2,
            "refused at the first landing past the upper bound"
        );
        let mut calls = 0;
        let n = run_until_stop(&b, |n| {
            calls += 1;
            Ok(n)
        });
        assert_eq!(
            n,
            Err("sync perf input did not reach 100 log bytes in 10 landings".to_string())
        );
        assert_eq!(calls, 10);
        assert_eq!(
            run_until_stop(&b, |_| Err("a failed landing".into())),
            Err("a failed landing".into())
        );
        // only the production constants select the real workload
        assert_eq!(
            (
                RELEASE_BOUNDS.low,
                RELEASE_BOUNDS.high,
                RELEASE_BOUNDS.max_landings
            ),
            (500_000_000, 516_777_216, 10_000)
        );
        assert_eq!(
            run_until_stop(&RELEASE_BOUNDS, |_| Ok(516_777_217)),
            Err("sync perf input ended past 516777216 log bytes".to_string())
        );
        let mut calls = 0u64;
        let n = run_until_stop(&RELEASE_BOUNDS, |_| {
            calls += 1;
            Ok(499_999_999)
        });
        assert_eq!(
            n,
            Err("sync perf input did not reach 500000000 log bytes in 10000 landings".to_string())
        );
        assert_eq!(calls, 10_000);
        assert_eq!(run_until_stop(&RELEASE_BOUNDS, |_| Ok(500_000_000)), Ok(1));
        assert_eq!(run_until_stop(&RELEASE_BOUNDS, |_| Ok(516_777_216)), Ok(1));

        // the first total at the target ends the run: a lower bound of exactly that total gives
        // the same landings, and one byte more asks for another
        let stop_at = |low: u64| {
            let d = tempfile::tempdir().unwrap();
            let b = Bounds { low, ..TINY };
            generate(&d.path().join("f"), &d.path().join("g"), &b, |_| {})
                .map(|f| f.repeated_landings)
        };
        assert_eq!(stop_at(facts.log_bytes), Ok(facts.repeated_landings));
        assert_eq!(
            stop_at(facts.log_bytes + 1),
            Ok(facts.repeated_landings + 1)
        );
        let d = tempfile::tempdir().unwrap();
        let guard = Bounds {
            max_landings: 1,
            low: facts.log_bytes + 1,
            ..TINY
        };
        assert_eq!(
            generate(&d.path().join("f"), &d.path().join("g"), &guard, |_| {}),
            Err(format!(
                "sync perf input did not reach {} log bytes in 1 landings",
                facts.log_bytes + 1
            ))
        );
        // the generator reaches the store through base APIs only, so its files carry into an
        // older build: no span map, dedup, delta-plan or compact call
        let src = include_str!("sync_perf.rs");
        let section =
            &src[src.find("// The generator\n").unwrap()..src.find("// The rows\n").unwrap()];
        for word in [
            "dedup",
            "spanmap",
            "plan_delta",
            "compact(",
            "punch",
            "snapshot_upgrade",
        ] {
            assert!(!section.to_lowercase().contains(word), "{word}");
        }
        // a refused run leaves the ids and the clock as it found them
        assert!(!rdy_model::ids_seeded_for_tests());
    }

    /// r5905: no input is overwritten. The checks come before either file is written, with the
    /// exact errors; the generator never touches the second path when the first is refused.
    #[test]
    fn r5905_generator_never_overwrites_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("full"), dir.path().join("genesis"));
        let texts = |f: &Path, g: &Path| generate(f, g, &TINY, |_| {}).unwrap_err();

        std::fs::write(&full, b"keep").unwrap();
        assert_eq!(
            texts(&full, &genesis),
            format!("sync perf input already exists: {}", full.display())
        );
        assert!(!genesis.exists(), "the other path is not written");
        assert_eq!(std::fs::read(&full).unwrap(), b"keep");
        std::fs::remove_file(&full).unwrap();

        std::fs::write(&genesis, b"keep").unwrap();
        assert_eq!(
            texts(&full, &genesis),
            format!("sync perf input already exists: {}", genesis.display())
        );
        assert!(!full.exists());
        assert_eq!(std::fs::read(&genesis).unwrap(), b"keep");
        std::fs::remove_file(&genesis).unwrap();

        assert_eq!(texts(&full, &full), "sync perf input paths must differ");
        let missing = dir.path().join("nowhere").join("full");
        assert_eq!(
            texts(&missing, &genesis),
            format!(
                "sync perf input parent does not exist: {}",
                missing.display()
            )
        );
        let missing_g = dir.path().join("nowhere").join("g");
        assert_eq!(
            texts(&full, &missing_g),
            format!(
                "sync perf input parent does not exist: {}",
                missing_g.display()
            )
        );
        assert!(!full.exists() && !genesis.exists());

        // the writer's inputs come from the environment, both of them
        let env = |full: Option<&str>, genesis: Option<&str>| {
            let (f, g) = (full.map(String::from), genesis.map(String::from));
            move |k: &str| match k {
                ENV_DUMP => f.clone(),
                ENV_GENESIS => g.clone(),
                _ => None,
            }
        };
        for (f, g) in [
            (None, None),
            (Some("a"), None),
            (None, Some("b")),
            (Some(""), Some("b")),
        ] {
            assert_eq!(
                write_inputs_from(&env(f, g)).unwrap_err(),
                "sync perf input generation needs RDY_QA_SYNC_DUMP and RDY_QA_SYNC_GENESIS_DUMP"
            );
        }
        let same = full.to_str().unwrap();
        assert_eq!(
            write_inputs_from(&env(Some(same), Some(same))).unwrap_err(),
            "sync perf input paths must differ"
        );

        // full and genesis are one repo; genesis holds no landing
        let t = tiny();
        let load = |file: &Path| {
            let d = tempfile::tempdir().unwrap();
            let p = d.path().join("p");
            std::fs::create_dir_all(&p).unwrap();
            rdy_engine::load::load(file, &p).expect("load");
            let r = Rdy::open(&p).unwrap();
            let out = (
                r.read().canon_head(),
                r.read().repo_id().unwrap().to_string(),
            );
            r.close().unwrap();
            out
        };
        let (full_canon, full_repo) = load(&t.full);
        let (genesis_canon, genesis_repo) = load(&t.genesis);
        assert_eq!(full_canon, Some(t.facts.canon));
        assert_eq!(genesis_canon, None, "genesis has no canon landing");
        assert_eq!(full_repo, genesis_repo);

        // the one-time writer is ignored: only the orchestrator runs it
        let src = include_str!("sync_perf.rs");
        let ignored = ["#[ignore]", "    fn r5905_write_sync_perf_inputs_once"].join("\n");
        assert!(src.contains(&ignored), "the writer is ignored");
    }

    /// The claims each cohort or control step wrote, from the events: (view, step, claims).
    fn cohort_events(events: &[Event]) -> Vec<(&str, usize, &[CohortClaim])> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Cohort {
                    view, step, claims, ..
                } => Some((view.as_str(), *step, &claims[..])),
                _ => None,
            })
            .collect()
    }

    /// The steps of the drift controls only.
    fn control_events(events: &[Event]) -> Vec<(&str, usize, &[CohortClaim])> {
        let mut all = cohort_events(events);
        all.retain(|(view, _, _)| view.starts_with("sync-control-"));
        all
    }

    /// The pack's default drift match percent (`rdy-standard` sets none): a restater matches its
    /// source at this much or more, and a control below it.
    const DRIFT_PCT: u32 = 60;

    /// The shingles of a body, and its word count.
    fn texture(body: &str) -> (usize, BTreeSet<u64>) {
        let words = rdy_engine::tensions::drift::text_of(body).words;
        (words, rdy_engine::tensions::drift::shingles(body))
    }

    /// r6809: the generated input holds restating text that drifts across landings, by
    /// construction and not by the padding. One cohort is eight disjoint source/restater pairs
    /// (16 eligible bodies of 64 ordered words, at least 48 distinct shingles each), the
    /// restater sharing at least 80% of its source's shingles and no pair sharing any with
    /// another; a nonmatching control beside each pair; five landings in all, batched over the
    /// pairs (sources, restaters, then three edits of the sources, each to a disjoint passage),
    /// so each source has four versions in four distinct landings. The cohort lands before the
    /// first repeated landing, so the size stop cannot end the run short of it, and canon holds
    /// the eight intended drifts between a source and its restater.
    #[test]
    fn r6809_input_has_cross_landing_drift() {
        use rdy_engine::tensions::TensionKind;
        let t = tiny();
        let cohort = control_events(&t.events);
        assert_eq!(CONTROL_LANDINGS, 5);
        assert_eq!(cohort.len() as u64, TINY.controls * CONTROL_LANDINGS);
        assert_eq!(
            t.facts.cohort_landings,
            TINY.controls * CONTROL_LANDINGS + TINY.cohorts * TINY.shape.landings()
        );
        // the cohort comes before the first repeated write, after the setup landing
        let first_repeat = t
            .events
            .iter()
            .position(|e| matches!(e, Event::Write { .. }))
            .expect("a repeated landing");
        let last_cohort = t
            .events
            .iter()
            .rposition(|e| matches!(e, Event::Cohort { .. }))
            .unwrap();
        assert!(last_cohort < first_repeat);
        assert!(t.facts.repeated_landings >= 1 && t.facts.repeated_landings <= TINY.max_landings);

        // each step's batch: the sources and controls, the restaters, then three source edits
        let sizes: Vec<usize> = cohort.iter().map(|(_, _, c)| c.len()).collect();
        assert_eq!(
            sizes,
            vec![
                2 * CONTROL_PAIRS,
                CONTROL_PAIRS,
                CONTROL_PAIRS,
                CONTROL_PAIRS,
                CONTROL_PAIRS
            ]
        );
        let views: BTreeSet<&str> = cohort.iter().map(|(v, _, _)| *v).collect();
        assert_eq!(views.len(), 5, "five landings, five views");
        let all: Vec<&CohortClaim> = cohort.iter().flat_map(|(_, _, c)| c.iter()).collect();
        let of = |pair: usize, role: CohortRole| -> Vec<(usize, &CohortClaim)> {
            cohort
                .iter()
                .flat_map(|(_, step, c)| c.iter().map(move |c| (*step, c)))
                .filter(|(_, c)| c.group == pair && c.role == role)
                .collect()
        };
        let mut eligible = 0;
        let mut seen: Vec<BTreeSet<u64>> = Vec::new();
        for pair in 0..CONTROL_PAIRS {
            let sources = of(pair, CohortRole::Source);
            let restaters = of(pair, CohortRole::Restater);
            let controls = of(pair, CohortRole::Control);
            assert_eq!(
                sources.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
                [0, 2, 3, 4]
            );
            assert_eq!(restaters.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [1]);
            assert_eq!(controls.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [0]);
            // one id for a source across its versions: they are edits, not new blocks
            assert!(sources.iter().all(|(_, c)| c.id == sources[0].1.id));
            let versions: Vec<(usize, BTreeSet<u64>)> =
                sources.iter().map(|(_, c)| texture(&c.body)).collect();
            for (words, set) in &versions {
                assert_eq!(*words, CONTROL_WORDS);
                assert!(set.len() >= 48, "{} distinct shingles", set.len());
            }
            let (rw, rset) = texture(&restaters[0].1.body);
            assert_eq!(rw, CONTROL_WORDS);
            let shared = versions[0].1.intersection(&rset).count();
            assert!(
                shared * 100 >= 80 * versions[0].1.len(),
                "restater shares {shared} of {}",
                versions[0].1.len()
            );
            eligible += 2;
            // the restating match is at the pack's drift threshold or more
            assert!(
                rdy_engine::tensions::drift::similarity_pct(&versions[0].1, &rset) >= DRIFT_PCT
            );
            // each edit takes the whole passage out: the four versions share nothing, and the
            // restater shares nothing with a later one
            for i in 0..versions.len() {
                for j in i + 1..versions.len() {
                    assert_eq!(versions[i].1.intersection(&versions[j].1).count(), 0);
                }
                if i > 0 {
                    assert_eq!(versions[i].1.intersection(&rset).count(), 0);
                }
            }
            // the control is a near miss: some shared words, below the threshold
            let (cw, cset) = texture(&controls[0].1.body);
            assert!(cw >= rdy_engine::tensions::drift::DRIFT_MIN_WORDS);
            let sim = rdy_engine::tensions::drift::similarity_pct(&versions[0].1, &cset);
            assert!(sim < DRIFT_PCT, "{sim}");
            seen.push(
                versions
                    .iter()
                    .flat_map(|(_, s)| s.iter().copied())
                    .chain(rset.iter().copied())
                    .collect(),
            );
        }
        assert_eq!(eligible, 2 * CONTROL_PAIRS, "16 eligible pair bodies");
        for a in 0..seen.len() {
            for b in a + 1..seen.len() {
                assert_eq!(
                    seen[a].intersection(&seen[b]).count(),
                    0,
                    "pairs {a} and {b}"
                );
            }
        }
        assert_eq!(all.len(), 6 * CONTROL_PAIRS);

        // canon holds the eight drifts the cohort was built for, and none for a control
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        rdy_engine::load::load(&t.full, &project).expect("load the full dump");
        let r = Rdy::open(&project).unwrap();
        let read = r.read();
        let drifts: Vec<Vec<rdy_model::BlockId>> = read
            .tensions()
            .unwrap()
            .iter()
            .filter(|t| t.kind == TensionKind::RestatementDrift)
            .map(|t| t.blocks())
            .collect();
        let id = |c: &CohortClaim| rdy_model::BlockId::parse(&c.id).unwrap();
        let mut pairs = 0;
        for pair in 0..CONTROL_PAIRS {
            let source = id(of(pair, CohortRole::Source)[0].1);
            let restater = id(of(pair, CohortRole::Restater)[0].1);
            let control = id(of(pair, CohortRole::Control)[0].1);
            let mut want = vec![source.clone(), restater];
            want.sort();
            if drifts.contains(&want) {
                pairs += 1;
            }
            assert!(
                drifts.iter().all(|b| !b.contains(&control)),
                "the control of pair {pair} drifts"
            );
        }
        assert_eq!(pairs, CONTROL_PAIRS, "{drifts:?}");
        drop(read);
        r.close().unwrap();
    }

    /// A pull publishes nothing, so a pull of these tests renders nothing.
    struct RendersNothing;

    impl rdy_engine::hub_publish::PublishRenderer for RendersNothing {
        fn capture(
            &self,
            _: &rdy_engine::ReadState,
            _: &Scope,
        ) -> Result<rdy_engine::render_inputs::RenderInputs, rdy_engine::RdyError> {
            Err(rdy_engine::RdyError::new(
                rdy_engine::E_INTERNAL,
                "a pull renders nothing",
                "report this as a bug",
            ))
        }

        fn render(
            &self,
            _: &rdy_engine::ReadState,
            _: &Scope,
            _: &str,
            _: &str,
            _: &rdy_engine::render_inputs::RenderInputs,
        ) -> Result<rdy_engine::hub_publish::RenderedUpload, rdy_engine::RdyError> {
            Err(rdy_engine::RdyError::new(
                rdy_engine::E_INTERNAL,
                "a pull renders nothing",
                "report this as a bug",
            ))
        }
    }

    /// What a cold client's pull of one landing found, against a full build over the same two
    /// states.
    struct ColdPull {
        /// The pulled set's tension ids equal a forced full build's.
        same_set: bool,
        /// The tensions the landing opened and resolved equal a forced full build's.
        same_moves: bool,
        resolved: usize,
        /// The blocks of each restatement drift the landing opened.
        drifts_opened: Vec<Vec<rdy_model::BlockId>>,
        /// The detector's counts over the pull and the set it built (candidate checks, history
        /// steps), and over a forced full build of the state after it.
        pulled: (u64, u64),
        full: (u64, u64),
    }

    /// A client that holds the state `drive(source, 0)` made, closed and opened again (no state
    /// of the engine is warm), pulls the one landing `drive(source, 1)` made. The counters are
    /// this thread's, so the pull runs here.
    fn cold_one_landing_pull(mut drive: impl FnMut(&mut Rdy, usize)) -> ColdPull {
        use rdy_engine::engine::{Engine, Local};
        use rdy_engine::hub_sync::{PullRequest, SyncService};
        use rdy_engine::tensions::TensionKind;
        use rdy_engine::tensions::drift::{candidate_pairs_checked, history_steps_read};

        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        let dir = tempfile::tempdir().unwrap();
        let source_dir = dir.path().join("hub");
        std::fs::create_dir(&source_dir).unwrap();
        let mut source = Rdy::init(&source_dir, "rdy-standard").unwrap();
        drive(&mut source, 0);

        let hub = Hub::start_with(Capture::Perf);
        let serve = |source: &Rdy| {
            let read = source.read();
            let tip = read.canon_head().unwrap();
            let repo_id = read.repo_id().unwrap();
            hub.serve(read);
            hub.set_canon(Some(tip), Some(repo_id.to_string()));
            tip
        };
        serve(&source);
        let home = Home::new(&hub);
        home.signed_in(hub.origin());
        let session = approver();
        let client = dir.path().join("client");
        let url = format!("{}{REMOTE_PATH}", hub.origin());
        rdy_engine::clone::clone_url_with_progress(
            &session,
            &url,
            &client,
            &home.config(),
            &mut |_| {},
        )
        .unwrap();

        // the next landing
        drive(&mut source, 1);
        let tip = serve(&source);

        let user_file = home.config();
        let install = rdy_engine::hub_types::Origin::parse(hub.origin()).unwrap();
        let fence = rdy_engine::hub_config::HubConfig::load(Some(&client), Some(&user_file))
            .and_then(|c| c.fence(&install))
            .unwrap();
        let api = rdy_engine::hub_http::HttpHubTransport::new(fence.clone()).unwrap();
        let wire = rdy_engine::hub_sync_wire::HttpSyncWire::new(
            rdy_engine::hub_http::HttpHubTransport::new(fence).unwrap(),
        );
        // the expected before-set comes from an earlier engine, closed before the pull
        let first = Local::open(&client).unwrap();
        let (before_set, before_full) = {
            let before = first.read();
            (
                before.tensions().unwrap(),
                before.tensions_rebuilt().unwrap(),
            )
        };
        first.close().unwrap();
        // reopened in this thread, with nothing built: a cold state
        let engine = Local::open(&client).unwrap();
        assert!(
            !engine.read().tensions_built(),
            "the tension set is unbuilt before the pull"
        );
        let (checks, steps) = (candidate_pairs_checked(), history_steps_read());
        SyncService::new(
            &client,
            &user_file,
            &api,
            &rdy_engine::hub_types::SystemHubClock,
            &wire,
            &RendersNothing,
        )
        .pull(&engine, &session, PullRequest::default())
        .unwrap();
        let after = engine.read();
        assert_eq!(after.canon_head(), Some(tip));
        let set = after.tensions().unwrap();
        let pulled = (
            candidate_pairs_checked() - checks,
            history_steps_read() - steps,
        );

        let (checks, steps) = (candidate_pairs_checked(), history_steps_read());
        let full = after.tensions_rebuilt().unwrap();
        let full_counts = (
            candidate_pairs_checked() - checks,
            history_steps_read() - steps,
        );
        let ids_of = |s: &rdy_engine::tensions::set::TensionSet| -> Vec<Hash> {
            s.iter().map(|t| t.id).collect()
        };
        let moves = |a: &rdy_engine::tensions::set::TensionSet,
                     b: &rdy_engine::tensions::set::TensionSet| {
            let (opened, resolved) = a.diff(b);
            (
                opened.iter().map(|t| t.id).collect::<Vec<_>>(),
                resolved.iter().map(|t| t.id).collect::<Vec<_>>(),
            )
        };
        let (opened, resolved) = moves(&before_set, &set);
        let same_moves = (opened.clone(), resolved.clone()) == moves(&before_full, &full);
        let drifts_opened = set
            .iter()
            .filter(|t| opened.contains(&t.id) && t.kind == TensionKind::RestatementDrift)
            .map(|t| t.blocks())
            .collect();
        let out = ColdPull {
            same_set: ids_of(&set) == ids_of(&full),
            same_moves,
            resolved: resolved.len(),
            drifts_opened,
            pulled,
            full: full_counts,
        };
        drop(after);
        engine.close().unwrap();
        hub.finish();
        source.close().unwrap();
        out
    }

    /// r6809: a client that holds a drift control up to its second landing, closed and opened
    /// again (no state of the engine is warm), pulls the third: the sources' first edits. The
    /// tension set it holds, and the tensions that landing opened and resolved, are those of a
    /// forced full build over the same two states, and the eight intended drifts are among
    /// them. The detector's own counts show the work was real, not an index visit: at least
    /// eight candidate pairs checked and eight history steps read.
    ///
    /// r6906 changes the claims this reads, not what it proves: the cohort it pulled was every
    /// cohort's recipe, and is now the explicit positive control ([`land_control`]), in a
    /// document of its own; the old test had written one document for it by hand first.
    #[test]
    fn r6809_cold_pull_matches_full_detection() {
        let mut ids = ControlIds::default();
        let mut claims: Vec<CohortClaim> = Vec::new();
        let pull = cold_one_landing_pull(|source, phase| {
            let steps = if phase == 0 { 0..2 } else { 2..3 };
            for step in steps {
                land_control(source, 0, step, &mut ids, &mut |e| {
                    if let Event::Cohort { claims: c, .. } = e {
                        claims.extend(c);
                    }
                })
                .unwrap();
            }
        });
        assert!(pull.same_set, "the pulled set is a full build's");
        assert!(pull.same_moves);
        assert_eq!(pull.resolved, 0);
        // the eight drifts the landing opened
        for pair in 0..CONTROL_PAIRS {
            let pick = |role| {
                let c = claims
                    .iter()
                    .find(|c| c.group == pair && c.role == role)
                    .unwrap();
                rdy_model::BlockId::parse(&c.id).unwrap()
            };
            let mut want = vec![pick(CohortRole::Source), pick(CohortRole::Restater)];
            want.sort();
            assert!(
                pull.drifts_opened.contains(&want),
                "pair {pair}: {:?}",
                pull.drifts_opened
            );
        }
        let (checks, steps) = pull.pulled;
        assert!(
            checks >= CONTROL_PAIRS as u64,
            "{checks} candidate pairs checked"
        );
        assert!(steps >= CONTROL_PAIRS as u64, "{steps} history steps read");
    }

    /// The one-time writer of the frozen inputs. The orchestrator runs it once, on the build that
    /// freezes them: `RDY_QA_SYNC_DUMP` and `RDY_QA_SYNC_GENESIS_DUMP` name two absent files. It
    /// prints the facts as JSON.
    #[test]
    #[ignore]
    fn r5905_write_sync_perf_inputs_once() {
        let facts = write_inputs_from(&|k| std::env::var(k).ok()).unwrap_or_else(|e| panic!("{e}"));
        println!("{}", serde_json::to_string_pretty(&facts.json()).unwrap());
    }

    /// A config on the tiny input, a report directory and limits that fit it exactly.
    fn tiny_config(report: &Path) -> (Config, Limits) {
        let t = tiny();
        (
            Config {
                dump: t.full.clone(),
                sha256: t.facts.full_sha256.clone(),
                report_dir: report.to_path_buf(),
            },
            Limits {
                file_max: u64::MAX,
                log_low: t.facts.log_bytes,
                log_high: t.facts.log_bytes,
            },
        )
    }

    /// r5905: both rows run the real CLI on a tiny input, five samples each, with a sampler that
    /// replaces the clock. The push puts the canon history on an empty hub; the clone is a URL
    /// clone into an absent directory with no base, and fetches every reachable object. Each run
    /// checks canon and the complete object inventory itself. No elapsed time is asserted.
    #[test]
    fn r5905_rows_measure_full_history() {
        let report = tempfile::tempdir().unwrap();
        let (cfg, limits) = tiny_config(report.path());
        let mut calls = 0u32;
        let mut sampler = |run: Run<'_>| -> Result<f64, String> {
            run()?;
            calls += 1;
            Ok(f64::from(calls))
        };
        let rows = measure_rows(&cfg, &limits, RUNS, &mut sampler).expect("both rows");
        assert_eq!(calls, 10);
        assert_eq!(
            rows.iter()
                .map(|m| (m.op.as_str(), m.runs))
                .collect::<Vec<_>>(),
            [("sync_push_500mb", 5), ("sync_pull_full_history_500mb", 5)]
        );
        // the injected samples 1..5 and 6..10
        assert_eq!((rows[0].median_ms, rows[0].p95_ms), (3.0, 5.0));
        assert_eq!((rows[1].median_ms, rows[1].p95_ms), (8.0, 10.0));

        let text = std::fs::read_to_string(report.path().join(REPORT_FILE)).unwrap();
        assert!(!report.path().join(format!("{REPORT_FILE}.tmp")).exists());
        let v: Value = serde_json::from_str(&text).unwrap();
        // the fields, in order
        let at = |needle: &str| {
            text.find(&format!("\"{needle}\""))
                .unwrap_or_else(|| panic!("{needle}"))
        };
        let order = [
            "source_sha256",
            "rdy",
            "target",
            "log_bytes",
            "history_bytes",
            "history_records",
            "runs",
        ];
        assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "{order:?}");
        let run_order = [
            "op",
            "run",
            "elapsed_ms",
            "raw_object_bytes",
            "wire_object_bytes",
            "put_requests",
            "get_requests",
            "write_requests",
            "server_elapsed_ms",
        ];
        let first_run = &text[at("runs")..];
        let pos = |needle: &str| first_run.find(&format!("\"{needle}\"")).unwrap();
        assert!(
            run_order.windows(2).all(|w| pos(w[0]) < pos(w[1])),
            "{run_order:?}"
        );
        assert!(
            !text.contains("publication_file_bytes") && !text.contains("client_peak_rss_bytes")
        );
        assert_eq!(v["source_sha256"], cfg.sha256);
        assert_eq!(v["target"], PUSH_TARGET);
        assert_eq!(v["log_bytes"], tiny().facts.log_bytes);
        assert_eq!(v["history_bytes"], tiny().facts.history_bytes);
        assert_eq!(v["history_records"], tiny().facts.history_records);
        let runs = v["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 10);
        for (i, run) in runs.iter().enumerate() {
            let (op, n) = if i < 5 {
                (PUSH_OP, i + 1)
            } else {
                (PULL_OP, i - 4)
            };
            assert_eq!(
                (run["op"].as_str(), run["run"].as_u64()),
                (Some(op), Some(n as u64))
            );
            assert!(run["raw_object_bytes"].as_u64().unwrap() > 0, "{run}");
            assert!(run["wire_object_bytes"].as_u64().unwrap() > 0, "{run}");
            if op == PUSH_OP {
                assert!(run["put_requests"].as_u64().unwrap() >= 1, "{run}");
                assert_eq!(run["write_requests"], 1);
                assert_eq!(run["get_requests"], 0);
                // the put bodies went as zstd
                assert!(
                    run["wire_object_bytes"].as_u64() < run["raw_object_bytes"].as_u64(),
                    "{run}"
                );
            } else {
                assert!(run["get_requests"].as_u64().unwrap() >= 1, "{run}");
                assert_eq!(run["put_requests"], 0);
                assert_eq!(run["write_requests"], 0);
            }
        }
    }

    /// r5905: the frozen input's identity and size are checked before any request. A wrong
    /// digest, a file past the limit, a log size at either side of its range and an absent file
    /// each refuse with the one error, and the sampler never runs.
    #[test]
    fn r5905_fixture_identity_and_size_are_checked() {
        let report = tempfile::tempdir().unwrap();
        let (cfg, limits) = tiny_config(report.path());
        let frozen = ERR_FROZEN.to_string();
        let run = |cfg: &Config, limits: &Limits| {
            let mut samples = 0;
            let mut sampler = |_: Run<'_>| -> Result<f64, String> {
                samples += 1;
                Ok(1.0)
            };
            let out = measure_rows(cfg, limits, RUNS, &mut sampler);
            (out.map(|_| ()), samples)
        };
        let bad = |c: &Config, l: &Limits| assert_eq!(run(c, l), (Err(frozen.clone()), 0));

        // a wrong digest, an absent file, a file past the limit
        bad(
            &Config {
                sha256: "0".repeat(64),
                ..cfg.clone()
            },
            &limits,
        );
        bad(
            &Config {
                dump: report.path().join("absent"),
                ..cfg.clone()
            },
            &limits,
        );
        let len = std::fs::metadata(&cfg.dump).unwrap().len();
        bad(
            &cfg,
            &Limits {
                file_max: len - 1,
                ..limits
            },
        );
        // the log size: each side of its range
        let log = tiny().facts.log_bytes;
        bad(
            &cfg,
            &Limits {
                log_low: log + 1,
                log_high: log + 10,
                ..limits
            },
        );
        bad(
            &cfg,
            &Limits {
                log_low: log - 10,
                log_high: log - 1,
                ..limits
            },
        );
        // the release limits refuse a tiny log, with the same text
        bad(&cfg, &Limits::RELEASE);
        assert_eq!(
            ERR_FROZEN,
            "sync perf needs the frozen full dump; log size must be 500000000 through 516777216 bytes"
        );
        assert_eq!(
            (
                Limits::RELEASE.file_max,
                Limits::RELEASE.log_low,
                Limits::RELEASE.log_high
            ),
            (2_147_483_648, 500_000_000, 516_777_216)
        );
        // a file at the limit is read; the digest is of its bytes
        assert!(
            check_file(
                &cfg,
                &Limits {
                    file_max: len,
                    ..limits
                }
            )
            .is_ok()
        );

        // the environment: the digest is 64 lowercase hex digits; the genesis is never read
        let env = |dump: Option<&str>, sha: Option<&str>, dir: Option<&str>| {
            let (d, s, r) = (
                dump.map(String::from),
                sha.map(String::from),
                dir.map(String::from),
            );
            move |k: &str| match k {
                ENV_DUMP => d.clone(),
                ENV_SHA256 => s.clone(),
                ENV_REPORT => r.clone(),
                ENV_GENESIS => Some("/nowhere/genesis".to_string()),
                _ => None,
            }
        };
        let good = "ab".repeat(32);
        for sha in [
            None,
            Some(""),
            Some("AB"),
            Some(&"AB".repeat(32)[..]),
            Some(&"ab".repeat(31)[..]),
            Some(&"ag".repeat(32)[..]),
        ] {
            let e = Config::from_env(&env(Some("d"), sha, Some("r"))).unwrap_err();
            assert_eq!(
                e,
                "sync perf needs RDY_QA_SYNC_DUMP_SHA256 as 64 lowercase hex digits"
            );
        }
        assert_eq!(
            Config::from_env(&env(None, Some(&good), Some("r"))).unwrap_err(),
            frozen
        );
        assert_eq!(
            Config::from_env(&env(Some("d"), Some(&good), None)).unwrap_err(),
            "sync perf needs RDY_QA_SYNC_REPORT_DIR"
        );
        let c = Config::from_env(&env(Some("d"), Some(&good), Some("r"))).unwrap();
        assert_eq!(
            (c.dump, c.report_dir),
            (PathBuf::from("d"), PathBuf::from("r"))
        );

        // the entry that selects a release workload takes no input of its own
        let src = include_str!("sync_perf.rs");
        let body = &src[..src.find("#[cfg(test)]\nmod tests").unwrap()];
        assert!(!body.contains("pub fn measure_rows") && !body.contains("pub fn measure_from"));
        assert!(body.contains("measure_rows(&cfg, &Limits::RELEASE, RUNS, &mut clock)"));
        assert_eq!(
            body.matches("Limits::RELEASE").count(),
            2,
            "its definition and its one use"
        );
    }

    /// r6701: the two one-landing pull rows run on the frozen full dump of the sync rows and on
    /// no other file. The measurement appends them after its two rows, from the same config; the
    /// digest is checked before the probe reads the file; and the file the config names is the
    /// one the probe serves. The large tier, which has no frozen input, does not measure them.
    #[test]
    fn r6701_pull_rows_use_the_frozen_sync_dump() {
        let report = tempfile::tempdir().unwrap();
        let (cfg, _) = tiny_config(report.path());
        let t = tiny();

        let mut rows = Vec::new();
        pull_one_rows(&cfg, 2, &mut rows).expect("both pull rows");
        assert_eq!(
            rows.iter()
                .map(|m| (m.op.as_str(), m.runs))
                .collect::<Vec<_>>(),
            [("sync_pull_one_landing", 2), ("sync_pull_no_change", 2)]
        );

        // another file under the frozen digest is refused, and gives no row
        let other = Config {
            dump: t.genesis.clone(),
            ..cfg.clone()
        };
        let mut rows = Vec::new();
        assert_eq!(
            pull_one_rows(&other, 2, &mut rows),
            Err(ERR_FROZEN.to_string())
        );
        assert!(rows.is_empty(), "{rows:?}");
        // under its own digest that file is the one the probe loads: genesis holds no landing
        let genesis = Config {
            sha256: t.facts.genesis_sha256.clone(),
            ..other
        };
        assert_eq!(
            pull_one_rows(&genesis, 2, &mut rows),
            Err("pull probe: the dump: it holds no landing".to_string())
        );
        assert!(rows.is_empty(), "{rows:?}");

        // the release measurement takes them from the config of its two rows, after those rows
        // have checked the frozen file whole
        let src = include_str!("sync_perf.rs");
        let body = &src[..src.find("#[cfg(test)]\nmod tests").unwrap()];
        let from = body.find("fn measure_from(").unwrap();
        let entry = &body[from..from + body[from..].find("\n}\n").unwrap()];
        let two = entry
            .find("measure_rows(&cfg, &Limits::RELEASE, RUNS, &mut clock)?")
            .expect("the two rows");
        let pulls = entry
            .find("pull_one_rows(&cfg, RUNS, &mut rows)?")
            .expect("the pull rows");
        assert!(two < pulls);
        assert!(body.contains("crate::perf::tier_sync_pull_one(rows, &cfg.dump, runs)"));
        let perf = include_str!("perf.rs");
        for tier in ["pub fn run_workload(", "fn run_large_tier("] {
            let from = perf.find(tier).expect(tier);
            let body = &perf[from..from + perf[from..].find("\n}\n").expect("its end")];
            assert!(!body.contains("tier_sync_pull_one"), "{tier}");
        }
    }

    /// A TLS client of one hub: one request, one reply.
    struct Client {
        config: Arc<rustls::ClientConfig>,
        port: u16,
    }

    impl Client {
        fn new(hub: &Hub) -> Client {
            use rustls::pki_types::{CertificateDer, pem::PemObject};
            let mut roots = rustls::RootCertStore::empty();
            for cert in CertificateDer::pem_slice_iter(hub.ca_pem.as_bytes()) {
                roots.add(cert.unwrap()).unwrap();
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let port = hub.origin().rsplit(':').next().unwrap().parse().unwrap();
            Client {
                config: Arc::new(config),
                port,
            }
        }

        /// The status and body of one request.
        fn send(
            &self,
            method: &str,
            target: &str,
            headers: &[(&str, &str)],
            body: &[u8],
        ) -> (u16, Vec<u8>) {
            let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
            let conn = rustls::ClientConnection::new(Arc::clone(&self.config), name).unwrap();
            let sock = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, sock);
            let mut head = format!(
                "{method} {target} HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: {}\r\nconnection: close\r\n",
                body.len()
            );
            for (n, v) in headers {
                head.push_str(&format!("{n}: {v}\r\n"));
            }
            head.push_str("\r\n");
            tls.write_all(head.as_bytes()).unwrap();
            tls.write_all(body).unwrap();
            tls.flush().unwrap();
            let mut reply = Vec::new();
            let _ = tls.read_to_end(&mut reply);
            let status = std::str::from_utf8(&reply[9..12]).unwrap().parse().unwrap();
            let at = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            (status, reply[at + 4..].to_vec())
        }
    }

    /// r5905: a perf-mode hub keeps counters and at most 4,096 entries, never a body. A zstd put
    /// body is decoded under the batch limits; the 4,097th request refuses and the stats then say
    /// so. A default-mode hub still keeps every body.
    #[test]
    fn r5905_perf_capture_does_not_retain_bodies() {
        // a batch: the history of one landing of a small project
        let proj = Proj::new(&["a"]);
        let r = Rdy::open(proj.path()).unwrap();
        let read = r.read();
        let mut batch = Vec::new();
        let report = rdy_engine::stream_export::write_history(
            &read,
            StreamPurpose::CanonHistory,
            read.canon_head().unwrap(),
            None,
            &BTreeSet::new(),
            &mut batch,
        )
        .unwrap();
        drop(read);
        r.close().unwrap();
        let framed = zstd::encode_all(&batch[..], 3).unwrap();
        assert!(framed.len() < batch.len());

        let hub = Hub::start_with(Capture::Perf);
        let client = Client::new(&hub);
        let put = |push: &str| format!("{SYNC_BASE}/objects/put?push={push}");
        // the state step says the hub takes zstd
        let (status, body) = client.send(
            "POST",
            &format!("{SYNC_BASE}/state"),
            &[],
            br#"{"views":[],"rdy":"0.58.0"}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["zstd"],
            true
        );
        // a compressed put and an identity put both work
        let (status, body) = client.send(
            "POST",
            &put("one"),
            &[("content-encoding", "zstd")],
            &framed,
        );
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["records"], report.records);
        assert_eq!(reply["bytes"], batch.len());
        let (status, _) = client.send("POST", &put("two"), &[], &batch);
        assert_eq!(status, 200);
        // a body that is not a frame, and an encoding the hub does not take, are refused
        let (status, _) = client.send(
            "POST",
            &put("three"),
            &[("content-encoding", "zstd")],
            b"not a frame",
        );
        assert_eq!(status, 422);
        let (status, _) = client.send(
            "POST",
            &put("four"),
            &[("content-encoding", "gzip")],
            &batch,
        );
        assert_eq!(status, 422);

        let stats = hub.perf().unwrap();
        assert_eq!(stats.requests, 5);
        assert_eq!(stats.put_requests, 4);
        assert_eq!(
            stats.raw_object_bytes,
            2 * batch.len() as u64 + 11 + batch.len() as u64
        );
        assert_eq!(
            stats.wire_object_bytes,
            (framed.len() + batch.len() + 11 + batch.len()) as u64
        );
        assert!(stats.entries.iter().all(|e| e.method == "POST"));
        assert_eq!(stats.entries[1].status, 200);
        assert_eq!(stats.entries[1].request_bytes, framed.len() as u64);
        assert_eq!(stats.entries[2].request_bytes, batch.len() as u64);
        assert!(stats.server_elapsed > Duration::ZERO);
        assert!(
            hub.requests().is_empty(),
            "no request, and so no body, is kept"
        );

        // the bound: 4,096 entries stay, the 4,097th refuses, and the stats say so for good
        let mut answered = 0;
        while stats.entries.len() + answered < PERF_ENTRIES {
            let (status, _) = client.send("GET", REMOTE_PATH, &[], b"");
            assert_eq!(status, 200);
            answered += 1;
        }
        assert_eq!(hub.perf().unwrap().entries.len(), PERF_ENTRIES);
        let (status, body) = client.send("GET", REMOTE_PATH, &[], b"");
        assert_eq!(status, 500);
        assert!(String::from_utf8_lossy(&body).contains(PERF_OVERFLOW));
        assert_eq!(
            hub.perf().unwrap_err(),
            "sync perf request log exceeds 4096 entries"
        );
        let (status, _) = client.send("GET", REMOTE_PATH, &[], b"");
        assert_eq!(status, 500);
        assert!(
            hub.perf().is_err(),
            "an overflowed log never reports success"
        );
        hub.finish();

        // the default mode: bodies are kept, and a zstd put is not advertised or decoded
        let hub = Hub::start();
        let client = Client::new(&hub);
        let (status, body) = client.send(
            "POST",
            &format!("{SYNC_BASE}/state"),
            &[],
            br#"{"views":[],"rdy":"0.58.0"}"#,
        );
        assert_eq!(status, 200);
        assert!(
            serde_json::from_slice::<Value>(&body)
                .unwrap()
                .get("zstd")
                .is_none()
        );
        let (status, _) = client.send("POST", &put("one"), &[], &batch);
        assert_eq!(status, 200);
        let kept = hub.requests();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1].body, batch);
        assert!(hub.perf().is_err());
        hub.finish();
    }

    /// r5905: the Gate arm of qa-perf appends the two reported rows after the workload, and the
    /// renderer-only arm does not; an absent or malformed input fails the run, it never skips.
    /// Both names are informational in the comparator, with the report's fields and errors.
    #[test]
    fn r5905_gate_binary_appends_reported_sync_rows() {
        let main = include_str!("bin/qa-perf.rs");
        let gate = &main[main.find("PerfMode::Gate =>").unwrap()
            ..main.find("PerfMode::Renderer10k =>").unwrap()];
        let renderer = &main[main.find("PerfMode::Renderer10k =>").unwrap()..];
        assert!(gate.contains("run_workload()") && gate.contains("rdy_qa::sync_perf::measure()"));
        assert!(gate.contains("rows.extend(sync)") && gate.contains("std::process::exit(1)"));
        assert!(!renderer.contains("sync_perf"));
        // run_workload never measures the rows: correctness tests call it
        let perf = include_str!("perf.rs");
        let from = perf.find("pub fn run_workload(").unwrap();
        let body = &perf[from..from + perf[from..].find("\n}\n").unwrap()];
        assert!(!body.contains("sync_perf") && !body.contains(PUSH_OP));

        // absent and malformed inputs fail, in order, before any file is read
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(measure_from(&env(&[])).unwrap_err(), ERR_FROZEN);
        assert_eq!(
            measure_from(&env(&[(ENV_DUMP, "/nowhere")])).unwrap_err(),
            "sync perf needs RDY_QA_SYNC_DUMP_SHA256 as 64 lowercase hex digits"
        );
        const SHA: &str = "0000000000000000000000000000000000000000000000000000000000000000";
        assert_eq!(
            measure_from(&env(&[(ENV_DUMP, "/nowhere"), (ENV_SHA256, SHA)])).unwrap_err(),
            "sync perf needs RDY_QA_SYNC_REPORT_DIR"
        );
        assert_eq!(
            measure_from(&env(&[
                (ENV_DUMP, "/nowhere"),
                (ENV_SHA256, SHA),
                (ENV_REPORT, "/nowhere/r")
            ]))
            .unwrap_err(),
            ERR_FROZEN
        );
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, b"x").unwrap();
        let report = Report {
            source_sha256: SHA.into(),
            rdy: "0".into(),
            target: PUSH_TARGET.into(),
            log_bytes: 0,
            history_bytes: 0,
            history_records: 0,
            runs: vec![],
        };
        assert_eq!(
            write_report(&blocker, &report).unwrap_err(),
            "sync perf could not write sync-500mb.json"
        );

        // the comparator: both rows are informational, recorded in every mode, never baselined
        assert_eq!(
            SYNC_OPS,
            ["sync_push_500mb", "sync_pull_full_history_500mb"]
        );
        let baseline: Value = serde_json::from_str(include_str!("../qa-baseline.json")).unwrap();
        for op in SYNC_OPS {
            assert_eq!(target_class(op), Some(TargetClass::NoTarget), "{op}");
            assert_eq!(crate::perf::spec_ceiling_ms(op), None, "{op}");
            assert_eq!(
                target_class(&format!("{op}_50k")),
                Some(TargetClass::NoTarget)
            );
            for class in baseline["classes"].as_object().unwrap().values() {
                assert!(class["ops"].get(op).is_none(), "{op} is not baselined");
            }
            let m = Measure {
                op: op.into(),
                median_ms: 1e9,
                p95_ms: 1e9,
                runs: 5,
            };
            for mode in [Mode::Compare, Mode::Record] {
                let v = compare(None, std::slice::from_ref(&m), mode);
                assert_eq!((v[0].status, v[0].pass), (Status::Recorded, true), "{op}");
                let text = v[0].spec_target.clone().unwrap();
                assert!(text.starts_with("recorded: "), "{text}");
                assert_eq!(text.contains(PUSH_TARGET), op == PUSH_OP, "{text}");
            }
        }
        assert_eq!(
            PUSH_TARGET,
            "Production push target: at most 60000 ms for client and hub together. This run uses a loopback hub."
        );
        // the rows and the other names stay apart
        assert_eq!(target_class("sync_push_500mb_extra"), None);
    }

    // -----------------------------------------------------------------------------------------
    // r6906: the clone row's completeness proof
    // -----------------------------------------------------------------------------------------

    /// The keys of the tiny input's canon history, in the order a history is fetched.
    fn tiny_keys() -> Vec<ObjectKey> {
        let t = tiny();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        rdy_engine::load::load(&t.full, &project).expect("load the full dump");
        let r = Rdy::open(&project).unwrap();
        let keys = history_keys(&r.read(), t.facts.canon).unwrap();
        r.close().unwrap();
        keys.into_iter().collect()
    }

    /// What a fetch of `want` asks for when a group whose reply does not `fit` is split in two
    /// and its halves are asked for in turn, front first (the client's schedule in
    /// `get_all_with`), starting from groups of `first` keys: the keys asked for in all, and the
    /// keys held at the end. A single key that does not fit is an error, as in the client.
    fn fetch_with_splits(
        want: &[ObjectKey],
        first: usize,
        fits: impl Fn(&[ObjectKey]) -> bool,
    ) -> Result<(u64, BTreeSet<ObjectKey>), String> {
        let (mut requested, mut held) = (0u64, BTreeSet::new());
        let mut split: Vec<&[ObjectKey]> = Vec::new();
        let mut rest = want;
        loop {
            let keys = match split.pop() {
                Some(k) => k,
                None if rest.is_empty() => break,
                None => {
                    let (k, r) = rest.split_at(first.min(rest.len()));
                    rest = r;
                    k
                }
            };
            requested += keys.len() as u64;
            if fits(keys) {
                held.extend(keys.iter().copied());
                continue;
            }
            if keys.len() == 1 {
                return Err("a key past the cap".to_string());
            }
            let (front, back) = keys.split_at(keys.len() / 2);
            split.push(back);
            split.push(front);
        }
        Ok((requested, held))
    }

    /// r6906: a clone whose fetch split a group and asked for its halves again holds the whole
    /// history, and the row accepts it. The keys asked for in all exceed the distinct keys by
    /// the repeats (the base compared the two for equality and refused, with the whole history
    /// held). The set of held keys is the proof and the repeats are counted.
    #[test]
    fn r6906_clone_accepts_complete_history_after_split_reasks() {
        let keys = tiny_keys();
        assert!(keys.len() >= 40, "{} keys", keys.len());
        let expected: BTreeSet<ObjectKey> = keys.iter().copied().collect();
        // groups of 16 keys, and a reply that holds at most 5 of them
        let (requested, held) =
            fetch_with_splits(&keys, 16, |g| g.len() <= 5).expect("the fetch ends");
        assert_eq!(
            held, expected,
            "every key came, though halves were asked again"
        );
        let distinct = keys.len() as u64;
        assert!(
            requested > distinct,
            "{requested} requests for {distinct} keys"
        );
        let work = check_clone_history(&held, &expected, requested).expect("a complete history");
        assert_eq!(
            work,
            CloneWork {
                distinct,
                requested,
                repeated: requested - distinct
            }
        );
        assert!(work.repeated > 0);
        // the count of repeats follows the schedule: each split asks its keys twice more
        let (again, _) = fetch_with_splits(&keys, 16, |g| g.len() <= 5).unwrap();
        assert_eq!(again, requested, "the schedule is deterministic");
        // a larger cap splits less, and asks again less
        let (fewer, _) = fetch_with_splits(&keys, 16, |g| g.len() <= 8).unwrap();
        assert!(fewer < requested && fewer >= distinct);
    }

    /// r6906: the set of held keys stays exact. A key missing or a key extra refuses, whatever
    /// the number of keys asked for; fewer keys asked for than held refuses too.
    #[test]
    fn r6906_clone_rejects_missing_or_extra_history() {
        let keys = tiny_keys();
        let expected: BTreeSet<ObjectKey> = keys.iter().copied().collect();
        let (requested, held) = fetch_with_splits(&keys, 16, |g| g.len() <= 5).unwrap();
        // a key missing, with the requests that would have satisfied the old equality
        for total in [requested, expected.len() as u64, expected.len() as u64 - 1] {
            let mut short = held.clone();
            let gone = *short.iter().next().unwrap();
            short.remove(&gone);
            assert_eq!(
                check_clone_history(&short, &expected, total),
                Err(ERR_CLONE_HISTORY.to_string()),
                "a key missing, {total} asked for"
            );
        }
        // a key extra
        let mut extra = held.clone();
        extra.insert(ObjectKey {
            kind: 255,
            hash: Hash::of(b"a key the input does not hold"),
        });
        for total in [requested, extra.len() as u64] {
            assert_eq!(
                check_clone_history(&extra, &expected, total),
                Err(ERR_CLONE_HISTORY.to_string()),
                "a key extra, {total} asked for"
            );
        }
        // one swapped for another: the same count, the wrong set
        let mut swapped = held.clone();
        let gone = *swapped.iter().next().unwrap();
        swapped.remove(&gone);
        swapped.insert(ObjectKey {
            kind: 255,
            hash: Hash::of(b"another key"),
        });
        assert_eq!(swapped.len(), held.len());
        assert_eq!(
            check_clone_history(&swapped, &expected, requested),
            Err(ERR_CLONE_HISTORY.to_string())
        );
        // the right set, asked for less than once each
        assert_eq!(
            check_clone_history(&held, &expected, expected.len() as u64 - 1),
            Err(ERR_CLONE_FETCH.to_string())
        );
        assert_eq!(
            check_clone_history(&held, &expected, 0),
            Err(ERR_CLONE_FETCH.to_string())
        );
        // the empty history of an empty input is complete, and asked for nothing
        assert_eq!(
            check_clone_history(&BTreeSet::new(), &BTreeSet::new(), 0),
            Ok(CloneWork {
                distinct: 0,
                requested: 0,
                repeated: 0
            })
        );
    }

    /// r6906: a clone that needed no split gives the same result it gave: every key asked for
    /// once, no repeats. The real CLI clones the tiny input from the loopback hub.
    #[test]
    fn r6906_clone_without_split_keeps_the_same_result() {
        let keys = tiny_keys();
        let expected: BTreeSet<ObjectKey> = keys.iter().copied().collect();
        let (requested, held) = fetch_with_splits(&keys, 16, |_| true).unwrap();
        assert_eq!(requested, expected.len() as u64);
        assert_eq!(
            check_clone_history(&held, &expected, requested),
            Ok(CloneWork {
                distinct: requested,
                requested,
                repeated: 0
            })
        );
        // and the row itself, on the real hub and the real CLI: no split on a tiny input
        let report = tempfile::tempdir().unwrap();
        let (cfg, limits) = tiny_config(report.path());
        let work = tempfile::tempdir().unwrap();
        let base = work.path().join("base");
        let input = load_input(&cfg, &limits, &base).expect("load the input");
        assert_eq!(input.keys, expected);
        let served = Rdy::open(&base).unwrap();
        let read = served.read();
        let mut sampler = |run: Run<'_>| -> Result<f64, String> {
            run()?;
            Ok(1.0)
        };
        let sample = pull_once(&read, &input, &cfg, &limits, &mut sampler).expect("the clone row");
        drop(read);
        served.close().unwrap();
        assert_eq!(sample.repeated_keys, 0);
        assert_eq!(sample.stats.get_keys, expected.len() as u64);
    }

    // -----------------------------------------------------------------------------------------
    // r6906: document isolation (temporary base form)
    // -----------------------------------------------------------------------------------------

    /// The assessment of one landing: its frame bytes in the log, the assessment records it
    /// added, and the blocks and issues of its scope.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct AssessmentProbe {
        frame_bytes: u64,
        records: u64,
        scope: usize,
        issues: usize,
    }

    fn assessment_totals(r: &Rdy) -> (u64, u64) {
        let bytes = r
            .log_bytes()
            .unwrap()
            .by_kind
            .iter()
            .filter(|k| k.kind == rdy_store::kinds::ASSESSMENT)
            .map(|k| k.bytes)
            .sum();
        let read = r.read();
        let canon = read.canon_head().unwrap();
        let records = history_keys(&read, canon)
            .unwrap()
            .iter()
            .filter(|k| k.kind == rdy_store::kinds::ASSESSMENT)
            .count() as u64;
        (bytes, records)
    }

    /// The second repeated landing of a store that `build` made after the setup.
    fn second_landing_assessment(build: impl FnOnce(&mut Rdy, &Setup)) -> AssessmentProbe {
        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        let (_dir, mut r) = crate::fixtures::project();
        let setup = land_setup(&mut r, &mut |_| {}).unwrap();
        build(&mut r, &setup);
        repeated_landing(&mut r, &setup.ids, 1, &mut |_| {}).unwrap();
        let before = assessment_totals(&r);
        let version = repeated_landing(&mut r, &setup.ids, 2, &mut |_| {}).unwrap();
        let after = assessment_totals(&r);
        let read = r.read();
        let version: Hash = version.parse().unwrap();
        let found = read
            .reader()
            .assessment_of_proposal(&version, read.seq())
            .unwrap()
            .expect("the landing's assessment");
        let a = read.reader().assessment(&found).unwrap();
        let probe = AssessmentProbe {
            frame_bytes: after.0 - before.0,
            records: after.1 - before.1,
            scope: a.scope.blocks.len(),
            issues: a.issues.len(),
        };
        drop(read);
        r.close().unwrap();
        probe
    }

    /// The document at the root of block `id` in `m`.
    fn doc_of(m: &rdy_engine::Materialized, id: &str) -> rdy_model::BlockId {
        let mut at = rdy_model::BlockId::parse(id).unwrap();
        while let Some(p) = m.get(&at).and_then(|b| b.parent.clone()) {
            at = p;
        }
        at
    }

    /// r6906: each cohort and each drift control is a document of its own, apart from the
    /// document the repeated landings edit. The base put every cohort under that document
    /// (one document for all of them, 33 scope blocks growing to 133 at four cohorts).
    #[test]
    fn r6906_cohorts_have_separate_documents() {
        let mut events = Vec::new();
        let b = Bounds {
            cohorts: 2,
            controls: 1,
            ..TINY
        };
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("f"), dir.path().join("g"));
        generate(&full, &genesis, &b, |e| events.push(e)).unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        rdy_engine::load::load(&full, &project).unwrap();
        let r = Rdy::open(&project).unwrap();
        let read = r.read();
        let m = read.materialized(&Scope::Canon).unwrap();

        // the document of the repeated landings: the edited claims' root
        let edited = events
            .iter()
            .find_map(|e| match e {
                Event::Write { .. } => Some(()),
                _ => None,
            })
            .is_some();
        assert!(edited);
        let mut docs_by_view: BTreeMap<String, BTreeSet<rdy_model::BlockId>> = BTreeMap::new();
        for e in &events {
            if let Event::Cohort {
                view, doc, claims, ..
            } = e
            {
                let owner = rdy_model::BlockId::parse(doc).unwrap();
                for c in claims {
                    assert_eq!(doc_of(&m, &c.id), owner, "{view}: claim {}", c.id);
                }
                let family = view.rsplit_once('-').unwrap().0.to_string();
                docs_by_view.entry(family).or_default().insert(owner);
            }
        }
        // one document for each of the three, each in every one of its landings
        assert_eq!(docs_by_view.len(), 3, "{:?}", docs_by_view.keys());
        for (family, docs) in &docs_by_view {
            assert_eq!(docs.len(), 1, "{family}");
        }
        let all: BTreeSet<_> = docs_by_view.values().flatten().cloned().collect();
        assert_eq!(all.len(), 3, "three cohort documents, all different");
        // none of them holds the repeated landings' claims
        let setup_doc = m
            .iter()
            .filter(|b| b.block_type == "doc")
            .map(|b| b.id.clone())
            .find(|d| !all.contains(d))
            .expect("the setup document");
        let edited_ids: BTreeSet<_> = m
            .iter()
            .filter(|b| b.body.starts_with("landing="))
            .map(|b| b.id.clone())
            .collect();
        assert_eq!(edited_ids.len(), EDITED);
        for id in &edited_ids {
            assert_eq!(doc_of(&m, &id.to_string()), setup_doc);
        }
        assert_eq!(m.iter().filter(|b| b.block_type == "doc").count(), 4);
        drop(read);
        r.close().unwrap();
    }

    /// r6906: the second repeated landing's assessment ignores the completed unrelated cohorts
    /// that came before it: with none, one, two and four, the same scope blocks, issues and
    /// records, and the same encoded bytes. The base grew with each cohort (7,474 / 12,242 /
    /// 17,011 / 26,548 bytes, 33 / 58 / 83 / 133 scope blocks, 51 / 91 / 131 / 211 issues at
    /// 0 / 1 / 2 / 4 cohorts): every cohort's blocks were in the edited document's scope.
    #[test]
    fn r6906_repeated_assessment_bytes_ignore_unrelated_cohorts() {
        let probes: Vec<(u64, AssessmentProbe)> = [0u64, 1, 2, 4]
            .iter()
            .map(|k| {
                (
                    *k,
                    second_landing_assessment(|r, _| {
                        for cohort in 0..*k {
                            land_cohort(r, cohort, &SMALL_SHAPE, &mut |_| {}).unwrap();
                        }
                    }),
                )
            })
            .collect();
        let base = &probes[0].1;
        assert_eq!(base.records, 1);
        for (k, p) in &probes {
            assert_eq!(p.scope, base.scope, "scope blocks at {k} cohorts");
            assert_eq!(p.issues, base.issues, "issues at {k} cohorts");
            assert_eq!(p.records, base.records, "records at {k} cohorts");
            assert_eq!(
                p.frame_bytes, base.frame_bytes,
                "assessment bytes at {k} cohorts"
            );
        }
        assert_eq!(base.scope, 33, "the setup document's blocks");
    }

    // -----------------------------------------------------------------------------------------
    // r6906: the census of a build, as the production census counted it
    // -----------------------------------------------------------------------------------------

    /// What a full tension build over canon counted, in the terms of the production census (the
    /// 0.68.0 ledger, 2026-12-06 08:47Z):
    ///
    /// - V, `versions`: the block versions reachable from canon's history;
    /// - E, `eligible`: of those, the versions of a block whose type has the normative or
    ///   informative trait and is not a decision, and whose body has at least
    ///   [`DRIFT_MIN_WORDS`] words (they can be a text drift compares);
    /// - H, `history_steps`: the history steps the canon form read in the build, each older
    ///   version of an edited block ([`history_steps_read`]);
    /// - C, `candidates`: the candidate pairs it checked ([`candidate_pairs_checked`]): a block
    ///   that holds one of the probed shingles of an older text, once for each such text;
    /// - the restating fraction is `restating_blocks / eligible_blocks`: of the canon blocks
    ///   that are eligible now, those whose text matches another eligible canon block's text at
    ///   the pack's drift threshold or more (the blocks a restatement relates).
    ///
    /// The production probe's source was a scratch file that was removed; these are the terms of
    /// the plan's census step, read from the plan's text, so the production figures and these
    /// are the same counts only to the extent that reading holds.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct Census {
        versions: u64,
        eligible: u64,
        history_steps: u64,
        candidates: u64,
        eligible_blocks: u64,
        restating_blocks: u64,
        drifts: u64,
        other_tensions: u64,
    }

    impl Census {
        fn ratio(a: u64, b: u64) -> f64 {
            a as f64 / b as f64
        }

        /// E/V, H/V, C/V and the restating fraction, as the ledger prints them.
        fn ratios(&self) -> [f64; 4] {
            [
                Self::ratio(self.eligible, self.versions),
                Self::ratio(self.history_steps, self.versions),
                Self::ratio(self.candidates, self.versions),
                Self::ratio(self.restating_blocks, self.eligible_blocks),
            ]
        }

        fn json(&self) -> Value {
            let [ev, hv, cv, restating] = self.ratios();
            json!({
                "V": self.versions, "E": self.eligible, "H": self.history_steps, "C": self.candidates,
                "E/V": ev, "H/V": hv, "C/V": cv,
                "C/H": Self::ratio(self.candidates, self.history_steps),
                "eligible_blocks": self.eligible_blocks, "restating_blocks": self.restating_blocks,
                "restating_fraction": restating,
                "drifts": self.drifts, "other_tensions": self.other_tensions,
            })
        }
    }

    /// The census of `r`'s canon: a full build of its tension set, counted on this thread.
    fn census(r: &Rdy) -> Census {
        use rdy_engine::tensions::TensionKind;
        use rdy_engine::tensions::drift::{
            DRIFT_MIN_WORDS, candidate_pairs_checked, history_steps_read, text_of,
        };
        let read = r.read();
        let canon = read.canon_head().expect("a canon");
        let pack = read.pack();
        let takes_part = |b: &rdy_model::Block| {
            b.block_type != rdy_model::decision::DECISION
                && pack.block_types.get(&b.block_type).is_some_and(|d| {
                    d.traits.contains(&rdy_schema::Trait::Normative)
                        || d.traits.contains(&rdy_schema::Trait::Informative)
                })
                && text_of(&b.body).words >= DRIFT_MIN_WORDS
        };
        let mut c = Census::default();
        for key in history_keys(&read, canon).unwrap() {
            if key.kind != rdy_store::kinds::BLOCK {
                continue;
            }
            c.versions += 1;
            let block = read.reader().get_block(&key.hash).unwrap();
            if takes_part(&block) {
                c.eligible += 1;
            }
        }
        // the restating fraction, over canon's current texts
        let m = read.materialized(&Scope::Canon).unwrap();
        let texts: Vec<BTreeSet<u64>> = m
            .iter()
            .filter(|b| takes_part(b))
            .map(|b| rdy_engine::tensions::drift::shingles(&b.body))
            .collect();
        let mut holders: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for (i, t) in texts.iter().enumerate() {
            for s in t {
                holders.entry(*s).or_default().push(i);
            }
        }
        let threshold = pack.drift_threshold() as u64;
        c.eligible_blocks = texts.len() as u64;
        for (i, t) in texts.iter().enumerate() {
            let mut shared: BTreeMap<usize, u64> = BTreeMap::new();
            for s in t {
                for j in &holders[s] {
                    if *j != i {
                        *shared.entry(*j).or_default() += 1;
                    }
                }
            }
            let restates = shared
                .iter()
                .any(|(j, n)| n * 100 / (t.len() as u64 + texts[*j].len() as u64 - n) >= threshold);
            c.restating_blocks += u64::from(restates);
        }
        // the full build, from nothing
        let (checks, steps) = (candidate_pairs_checked(), history_steps_read());
        let set = read.tensions_rebuilt().unwrap();
        c.candidates = candidate_pairs_checked() - checks;
        c.history_steps = history_steps_read() - steps;
        for t in set.iter() {
            match t.kind == TensionKind::RestatementDrift {
                true => c.drifts += 1,
                false => c.other_tensions += 1,
            }
        }
        c
    }

    /// A project of the setup, `controls` drift controls and `cohorts` bulk cohorts of `shape`,
    /// and no repeated landing.
    fn built(cohorts: u64, controls: u64, shape: &Shape) -> (tempfile::TempDir, Rdy) {
        let (dir, mut r) = crate::fixtures::project();
        land_setup(&mut r, &mut |_| {}).unwrap();
        for control in 0..controls {
            let mut made = ControlIds::default();
            for step in 0..CONTROL_LANDINGS as usize {
                land_control(&mut r, control, step, &mut made, &mut |_| {}).unwrap();
            }
        }
        for cohort in 0..cohorts {
            land_cohort(&mut r, cohort, shape, &mut |_| {}).unwrap();
        }
        (dir, r)
    }

    /// One bulk cohort's share of the census, from its shape alone: V, E, H, C, its eligible
    /// blocks and the blocks that restate or are restated. A cohort is its own document, so the
    /// share does not depend on the cohorts beside it.
    fn cohort_share(shape: &Shape) -> Census {
        let (restaters, loners) = shape.made_counts();
        let (s, e) = (shape.sources as u64, shape.edits as u64);
        let (restaters, loners) = (restaters as u64, loners as u64);
        let eligible = s * (e + 1) + restaters + loners;
        Census {
            // the document, and each section in each of its versions
            versions: eligible + 1 + shape.sections as u64 * (e + 1),
            eligible,
            // each older text of each source
            history_steps: s * e,
            // each restater is a candidate for each older text of its source
            candidates: e * restaters,
            eligible_blocks: s + restaters + loners,
            // a restater, and the source it restates (once)
            restating_blocks: restaters + restaters.min(s),
            drifts: 0,
            other_tensions: 0,
        }
    }

    /// The census of the setup alone: 33 blocks, 20 of them eligible (the edited claims; the ten
    /// dependents are too short), and the one tension the setup opens.
    fn setup_share() -> Census {
        Census {
            versions: 33,
            eligible: 20,
            eligible_blocks: 20,
            other_tensions: 1,
            ..Census::default()
        }
    }

    fn plus(a: &Census, b: &Census, times: u64) -> Census {
        Census {
            versions: a.versions + times * b.versions,
            eligible: a.eligible + times * b.eligible,
            history_steps: a.history_steps + times * b.history_steps,
            candidates: a.candidates + times * b.candidates,
            eligible_blocks: a.eligible_blocks + times * b.eligible_blocks,
            restating_blocks: a.restating_blocks + times * b.restating_blocks,
            drifts: a.drifts + times * b.drifts,
            other_tensions: a.other_tensions + times * b.other_tensions,
        }
    }

    /// Three fan-outs and edit histories: a source for each restater and a loner now and then,
    /// three restaters for each of two sources, and one source edited eight times with no
    /// restater at all.
    const FANOUT_SHAPE: Shape = Shape {
        sources: 2,
        edits: 6,
        creates: &[Made::Restater],
        sections: 1,
        words: BASE_WORDS,
    };
    const LONG_SHAPE: Shape = Shape {
        sources: 1,
        edits: 8,
        creates: &[Made::Loner, Made::Nothing],
        sections: 1,
        words: BASE_WORDS,
    };

    /// r6906: a small cohort's counts are exact and follow its shape. For each shape, the census
    /// of a full build after open is the setup's plus each cohort's share, for one cohort and
    /// for two (so they add up: a cohort's work does not depend on the cohorts beside it), and
    /// the exact figures are pinned:
    ///
    /// | shape | V | E | H | C | restating / eligible blocks |
    /// |---|---|---|---|---|---|
    /// | small (3 sources, 4 edits, 3 restaters, 1 loner) | 30 | 19 | 12 | 12 | 6 / 7 |
    /// | fan-out (2 sources, 6 edits, 6 restaters) | 28 | 20 | 12 | 36 | 8 / 8 |
    /// | long history (1 source, 8 edits, 4 loners) | 23 | 13 | 8 | 0 | 0 / 5 |
    ///
    /// (shares of one cohort; the build adds the setup's 33 / 20 / 0 / 0). The cold one-landing
    /// pull of a cohort's last landing reads the history of the sources that landing wrote and
    /// the candidates of those texts, and nothing of a block it left alone.
    #[test]
    fn r6906_small_shape_pins_versions_eligibility_history_and_candidates() {
        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        let literal = |shape: &Shape| {
            let c = cohort_share(shape);
            (
                c.versions,
                c.eligible,
                c.history_steps,
                c.candidates,
                c.restating_blocks,
                c.eligible_blocks,
            )
        };
        assert_eq!(literal(&SMALL_SHAPE), (30, 19, 12, 12, 6, 7));
        assert_eq!(literal(&FANOUT_SHAPE), (28, 20, 12, 36, 8, 8));
        assert_eq!(literal(&LONG_SHAPE), (23, 13, 8, 0, 0, 5));
        for shape in [&SMALL_SHAPE, &FANOUT_SHAPE, &LONG_SHAPE] {
            for cohorts in [1u64, 2] {
                let (_dir, r) = built(cohorts, 0, shape);
                let got = census(&r);
                r.close().unwrap();
                assert_eq!(
                    got,
                    plus(&setup_share(), &cohort_share(shape), cohorts),
                    "{shape:?} at {cohorts} cohorts"
                );
                assert_eq!((got.drifts, got.other_tensions), (0, 1));
            }
        }

        // a cold client pulls the last landing of one cohort
        let mut ids = CohortIds::default();
        let shape = SMALL_SHAPE;
        let pull = cold_one_landing_pull(|source, phase| {
            let steps = match phase {
                0 => {
                    land_setup(source, &mut |_| {}).unwrap();
                    0..shape.edits
                }
                _ => shape.edits..shape.edits + 1,
            };
            land_cohort_steps(source, 0, &shape, steps, &mut ids, &mut |_| {}).unwrap();
        });
        assert!(pull.same_set && pull.same_moves);
        assert!(pull.drifts_opened.is_empty() && pull.resolved == 0);
        // the cold client's pull rebuilds in full: the same checks and steps as a full build
        // after open, which are the cohort's own (production counted the two alike)
        let share = cohort_share(&shape);
        assert_eq!(pull.full, (share.candidates, share.history_steps));
        assert_eq!(pull.pulled, pull.full);
    }

    /// The census of a generated input of `b`, loaded and opened as a client would, and its
    /// facts.
    fn generated_census(b: &Bounds) -> (Census, InputFacts) {
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("f"), dir.path().join("g"));
        let facts = generate(&full, &genesis, b, |_| {}).unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        rdy_engine::load::load(&full, &project).expect("load the full dump");
        let r = Rdy::open(&project).unwrap();
        let got = census(&r);
        r.close().unwrap();
        (got, facts)
    }

    /// One drift control's share of the census: eight sources of four texts, eight restaters
    /// and eight near misses (24 eligible blocks, none restating at the drift threshold now:
    /// every source was edited away from the text its restater holds), and eight drifts.
    fn control_share() -> Census {
        Census {
            versions: 1 + 1 + 8 * 4 + 8 + 8,
            eligible: 8 * 4 + 8 + 8,
            history_steps: 8 * 3,
            candidates: 15,
            eligible_blocks: 24,
            restating_blocks: 0,
            drifts: 8,
            other_tensions: 0,
        }
    }

    /// What `b` makes, from its parts: the setup, each control, each bulk cohort, and each
    /// repeated landing (20 edited claims, each one more eligible version and one more history
    /// step, and no candidate: no block holds a shingle of their text). The first bulk cohort
    /// of an input with no control has nothing older than itself, so the full build ends the
    /// walk of each of its sources one text early: one history step of each source, and one
    /// candidate check for each of its restaters, fewer.
    fn generated_model(b: &Bounds, repeated: u64) -> Census {
        let mut c = plus(&setup_share(), &control_share(), b.controls);
        c = plus(&c, &cohort_share(&b.shape), b.cohorts);
        c.versions += repeated * EDITED as u64;
        c.eligible += repeated * EDITED as u64;
        c.history_steps += repeated * EDITED as u64;
        if b.controls == 0 && b.cohorts > 0 {
            let (restaters, _) = b.shape.made_counts();
            c.history_steps -= b.shape.sources as u64;
            c.candidates -= restaters as u64;
        }
        c
    }

    /// r6906: the generated input's census is its parts': for a tiny input with a control and a
    /// cohort, with one cohort alone and with two, a full build after open counts the setup, the
    /// control, each cohort and each repeated landing at their shares, and a loaded dump opens
    /// to the same counts as the project that wrote it. The drifts are the control's eight.
    #[test]
    fn r6906_generated_input_census_follows_its_parts() {
        for (cohorts, controls) in [(1u64, 1u64), (1, 0), (2, 0), (0, 1)] {
            let b = Bounds {
                cohorts,
                controls,
                ..TINY
            };
            let (got, facts) = generated_census(&b);
            assert_eq!(
                got,
                generated_model(&b, facts.repeated_landings),
                "{cohorts} cohorts, {controls} controls, {} repeated",
                facts.repeated_landings
            );
            assert_eq!(got.drifts, 8 * controls);
            assert_eq!((facts.cohorts, facts.controls), (cohorts, controls));
            assert_eq!(
                facts.cohort_landings,
                controls * CONTROL_LANDINGS + cohorts * b.shape.landings()
            );
        }
    }

    /// r6906: the explicit controls. The positive control still drifts (eight drifts, one for
    /// each pair, and none for a near miss), and it is the only place the input opens a drift.
    /// The bulk cohort does the work that drift does and opens none: it reads history steps and
    /// checks candidates, and its restaters hold more than the drift threshold of their
    /// sources' text, so a detector that is off or an edit that removed the shared text would
    /// show here. Added to each other, the two contribute their own counts.
    #[test]
    fn r6906_positive_and_negative_drift_controls() {
        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        let shape = SMALL_SHAPE;

        let (_d, r) = built(0, 1, &shape);
        let positive = census(&r);
        r.close().unwrap();
        assert_eq!(positive, plus(&setup_share(), &control_share(), 1));
        assert_eq!(positive.drifts, 8);

        let (_d, r) = built(2, 0, &shape);
        let negative = census(&r);
        r.close().unwrap();
        assert_eq!(negative.drifts, 0, "the bulk cohorts open no drift");
        assert_eq!(
            negative.other_tensions, 1,
            "and no other tension: the setup's one"
        );
        assert_eq!(negative.history_steps, 24);
        assert_eq!(negative.candidates, 24);
        // the restatement holds: each restater is more than the threshold of its source's text
        assert_eq!(negative.restating_blocks, 12);
        let src = source_text(0, 0, 3, &shape.words);
        let res = restater_text(0, 0, 1, &shape.words);
        let sim = rdy_engine::tensions::drift::similarity_pct(
            &rdy_engine::tensions::drift::shingles(&src),
            &rdy_engine::tensions::drift::shingles(&res),
        );
        assert!(sim >= DRIFT_PCT, "{sim}");
        // and each edit leaves every shingle a restater shares in the source's new text
        for v in 0..=shape.edits {
            let kept = rdy_engine::tensions::drift::shingles(&source_text(0, 0, v, &shape.words));
            let shared: BTreeSet<u64> = kept
                .intersection(&rdy_engine::tensions::drift::shingles(&res))
                .copied()
                .collect();
            let last = rdy_engine::tensions::drift::shingles(&source_text(
                0,
                0,
                shape.edits,
                &shape.words,
            ));
            assert!(shared.is_subset(&last), "version {v}");
        }

        let (_d, r) = built(2, 1, &shape);
        let both = census(&r);
        r.close().unwrap();
        assert_eq!(both.drifts, 8, "the control's, and the bulk adds none");
        assert_eq!(both.candidates, positive.candidates + negative.candidates);
        assert_eq!(
            both.history_steps,
            positive.history_steps + negative.history_steps
        );
    }

    /// The production census of the 0.68.0 ledger (2026-12-06 08:47Z, dump sha256 04befc13…d97a):
    /// V, E, H, C and the restating fraction.
    const PRODUCTION: Census = Census {
        versions: 43_751,
        eligible: 28_136,
        history_steps: 25_970,
        candidates: 17_455,
        eligible_blocks: 0,
        restating_blocks: 0,
        drifts: 0,
        other_tensions: 0,
    };
    const PRODUCTION_RESTATING: f64 = 0.711;

    /// r6906: the release cohort, built whole once: its counts are the shape's (V 975, E 624, H
    /// 576, C 384, 48 eligible blocks of which 32 restate or are restated) and its ratios sit
    /// near the production census's. Differences stay: the restating fraction is 0.667 against
    /// 0.711, and a release input adds the repeated landings, each 20 eligible versions and 20
    /// history steps and no candidate, which raise E/V and H/V and lower C/V as they grow.
    #[test]
    fn r6906_release_shape_matches_its_counted_expectations() {
        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        let share = cohort_share(&PRODUCTION_SHAPE);
        assert_eq!(
            (
                share.versions,
                share.eligible,
                share.history_steps,
                share.candidates,
                share.eligible_blocks,
                share.restating_blocks
            ),
            (975, 624, 576, 384, 48, 32)
        );
        let (_d, r) = built(1, 0, &PRODUCTION_SHAPE);
        let got = census(&r);
        r.close().unwrap();
        assert_eq!(got, plus(&setup_share(), &share, 1));
        // the cohort's own ratios against production's
        let [ev, hv, cv, restating] = share.ratios();
        let prod = PRODUCTION.ratios();
        for (name, mine, theirs) in [
            ("E/V", ev, prod[0]),
            ("H/V", hv, prod[1]),
            ("C/V", cv, prod[2]),
            ("restating fraction", restating, PRODUCTION_RESTATING),
        ] {
            assert!(
                (mine - theirs).abs() < 0.05,
                "{name}: {mine:.3} against production {theirs:.3}"
            );
        }
    }

    /// The counts of a store at one point of a build: log bytes, and what its canon history holds.
    fn probe_row(label: &str, dir: &Path, r: &Rdy) -> Value {
        let read = r.read();
        let canon = read.canon_head().expect("a canon");
        let c = history_count(&read, canon).unwrap();
        json!({
            "at": label, "log_bytes": segment_bytes(dir).unwrap(),
            "records": c.records, "versions": c.versions, "edges": c.edges,
        })
    }

    /// Counts for K = 0..3 release cohorts and three repeated landings after them: log bytes,
    /// records, block versions and graph edges. Read by hand, to size the release input.
    #[test]
    #[ignore]
    fn r6914_probe_counts() {
        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        let (dir, mut r) = crate::fixtures::project();
        let setup = land_setup(&mut r, &mut |_| {}).unwrap();
        println!("{}", probe_row("K0", dir.path(), &r));
        for k in 0..3 {
            land_cohort(&mut r, k, &PRODUCTION_SHAPE, &mut |_| {}).unwrap();
            println!("{}", probe_row(&format!("K{}", k + 1), dir.path(), &r));
        }
        for l in 1..=3 {
            repeated_landing(&mut r, &setup.ids, l, &mut |_| {}).unwrap();
            println!("{}", probe_row(&format!("K3R{l}"), dir.path(), &r));
        }
        r.close().unwrap();
    }

    // -----------------------------------------------------------------------------------------
    // r6914: the frozen input stays inside the stream limits
    // -----------------------------------------------------------------------------------------

    /// The log bytes and the canon history's counts of `r`, which lives in `dir`.
    fn log_and_history(dir: &Path, r: &Rdy) -> (u64, HistoryCount) {
        let read = r.read();
        let canon = read.canon_head().expect("a canon");
        (
            segment_bytes(dir).unwrap(),
            history_count(&read, canon).unwrap(),
        )
    }

    /// A project of the setup and one cohort of `shape`: what the cohort added to the log and to
    /// the canon history, and the bytes of the claim texts it wrote.
    fn one_cohort(shape: &Shape) -> (u64, HistoryCount, u64) {
        let (dir, mut r) = crate::fixtures::project();
        land_setup(&mut r, &mut |_| {}).unwrap();
        let (bytes, count) = log_and_history(dir.path(), &r);
        let mut texts = 0u64;
        land_cohort(&mut r, 0, shape, &mut |e| {
            if let Event::Cohort { claims, .. } = e {
                texts += claims.iter().map(|c| c.body.len() as u64).sum::<u64>();
            }
        })
        .unwrap();
        let (after, counted) = log_and_history(dir.path(), &r);
        r.close().unwrap();
        (
            after - bytes,
            HistoryCount {
                records: counted.records - count.records,
                versions: counted.versions - count.versions,
                edges: counted.edges - count.edges,
            },
            texts,
        )
    }

    /// Production's log (the assessment census, 489.6 MB) over its block versions (the 0.68.0
    /// census, V 43,751): about 11.2 KB a version.
    const PRODUCTION_BYTES_PER_VERSION: u64 = 11_190;

    /// r6914: the text a cohort writes sets the bytes of a version, and nothing else. With the
    /// text 4 times as long a small cohort holds the same versions, records and graph edges, and
    /// its log grows by twice the bytes of the texts it wrote (two records hold each body).
    /// A release cohort, with the release text, weighs a version at about what production's
    /// does (11,276 bytes against 11,190): the earlier text made it 1,465 bytes, 7.6 times too
    /// light, at 1,429,081 bytes a cohort.
    #[test]
    fn r6914_cohort_text_sets_bytes_per_version() {
        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        let long = Shape {
            words: Words {
                head: 4 * BASE_WORDS.head,
                tail: 4 * BASE_WORDS.tail,
            },
            ..SMALL_SHAPE
        };
        let (short_bytes, short_count, short_texts) = one_cohort(&SMALL_SHAPE);
        let (long_bytes, long_count, long_texts) = one_cohort(&long);
        assert_eq!(long_count, short_count, "the words add no record or edge");
        assert!(long_texts > 3 * short_texts, "{long_texts} / {short_texts}");
        assert_eq!(
            long_bytes - short_bytes,
            2 * (long_texts - short_texts),
            "the log grows by twice the bytes of the texts: two records hold each body"
        );

        // the release cohort: 1 cohort of the release shape and text
        let (bytes, count, _) = one_cohort(&PRODUCTION_SHAPE);
        assert_eq!(count.versions, 975);
        assert_eq!(count.edges, RELEASE_COHORT_EDGES);
        let per_version = bytes / count.versions;
        assert!(
            per_version.abs_diff(PRODUCTION_BYTES_PER_VERSION) * 10 <= PRODUCTION_BYTES_PER_VERSION,
            "{per_version} bytes a version ({bytes} for {} versions) against production's {PRODUCTION_BYTES_PER_VERSION}",
            count.versions
        );
        assert_eq!(bytes, RELEASE_COHORT_BYTES);
    }

    /// The graph edges of one release cohort (V 975), counted as the stream's walk counts them
    /// (the text adds none), and the log bytes of the first one at the release text.
    const RELEASE_COHORT_EDGES: u64 = 3_228;
    const RELEASE_COHORT_BYTES: u64 = 10_995_006;
    /// The setup's graph edges, and what one repeated landing adds, in edges and bytes.
    const SETUP_EDGES: u64 = 79;
    const REPEATED_EDGES: u64 = 95;
    const REPEATED_BYTES: u64 = 101_700;
    const SETUP_BYTES: u64 = 100_982;

    /// r6914: the graph edges are exact and follow the cohorts and the repeated landings. A
    /// small cohort adds the same edges at the first, the second and the third (they sum:
    /// each is a document of its own), a repeated landing adds 95 whatever the cohorts before
    /// it, and the release shape's model (79 + 3,228 K + 95 R) stays inside the budget at the
    /// release's K and any R its stop allows.
    #[test]
    fn r6914_edges_per_cohort_and_repeat_are_pinned() {
        let _ids = SeededIds::new();
        let _clock = pin_clock(CLOCK_MS);
        for (shape, per_cohort) in [
            (&SMALL_SHAPE, 146u64),
            (&FANOUT_SHAPE, 170),
            (&LONG_SHAPE, 188),
        ] {
            let (dir, mut r) = crate::fixtures::project();
            let setup = land_setup(&mut r, &mut |_| {}).unwrap();
            let mut edges = vec![log_and_history(dir.path(), &r).1.edges];
            for cohort in 0..3 {
                land_cohort(&mut r, cohort, shape, &mut |_| {}).unwrap();
                edges.push(log_and_history(dir.path(), &r).1.edges);
            }
            assert_eq!(edges[0], SETUP_EDGES);
            for k in 1..4 {
                assert_eq!(edges[k] - edges[k - 1], per_cohort, "{shape:?}: cohort {k}");
            }
            // a repeated landing, after the cohorts
            for l in 1..=3 {
                repeated_landing(&mut r, &setup.ids, l, &mut |_| {}).unwrap();
                let now = log_and_history(dir.path(), &r).1.edges;
                assert_eq!(
                    now - edges.last().unwrap(),
                    REPEATED_EDGES,
                    "{shape:?}: landing {l}"
                );
                edges.push(now);
            }
            r.close().unwrap();
        }

        // the release model (79 + 3,228 K + 95 R edges; 100,982 + 10,995,006 K + 101,700 R bytes,
        // the cohort at its first, 44 bytes more for each later one) against the stop
        // range and the budget. The stop rule runs repeated landings until the log reaches
        // 500,000,000 (at least one), and refuses a log past 516,777,216.
        let model_edges =
            |k: u64, r: u64| SETUP_EDGES + RELEASE_COHORT_EDGES * k + REPEATED_EDGES * r;
        let model_bytes =
            |k: u64, r: u64| SETUP_BYTES + RELEASE_COHORT_BYTES * k + REPEATED_BYTES * r;
        let repeats = |k: u64| {
            LOG_LOW
                .saturating_sub(model_bytes(k, 0))
                .div_ceil(REPEATED_BYTES)
                .max(1)
        };
        // a K meets both limits when its stop lands in the range with the edges inside the
        // budget, and its repeated landings are the few hundred (at most 1,400, the share of the
        // 250 cohorts the earlier model took to its end) that leave the ratios near production's
        let fits = |k: u64| {
            let r = repeats(k);
            (LOG_LOW..=LOG_HIGH).contains(&model_bytes(k, r))
                && model_edges(k, r) <= EDGE_BUDGET
                && r <= 1_400
        };
        let range: Vec<u64> = (0..=400).filter(|k| fits(*k)).collect();
        assert_eq!(
            (range.first(), range.last()),
            (Some(&33), Some(&46)),
            "{range:?}"
        );
        assert_eq!(range.len(), 14, "one run of consecutive Ks");
        assert!(range.contains(&RELEASE_COHORTS));
        // the release's K: 51 repeated landings, about 150,000 edges, a log of 500.0 MB
        let (k, r) = (RELEASE_COHORTS, repeats(RELEASE_COHORTS));
        assert_eq!(r, 51);
        assert_eq!(model_edges(k, r), 150_184);
        // the edges are far from the budget at any K of the range
        assert!(model_edges(46, repeats(46)) * 3 < EDGE_BUDGET);
        // the earlier text (1,429,250 bytes a cohort) needed 340 cohorts for the same log, 1.1
        // million edges: the failed run, past the stream's limit
        assert_eq!(model_edges(340, 140), 1_110_899);
        assert!(model_edges(340, 140) > MAX_EDGES);
    }

    /// r6914: the writer counts the canon history's graph edges once the cohorts are landed,
    /// and refuses at once past its budget, naming the edges counted, before any repeated
    /// landing. At the budget it goes on.
    #[test]
    fn r6914_writer_refuses_over_the_edge_budget_before_repeats() {
        let counted = |b: &Bounds| {
            let _ids = SeededIds::new();
            let _clock = pin_clock(CLOCK_MS);
            let (dir, mut r) = crate::fixtures::project();
            land_setup(&mut r, &mut |_| {}).unwrap();
            for cohort in 0..b.cohorts {
                land_cohort(&mut r, cohort, &b.shape, &mut |_| {}).unwrap();
            }
            let edges = log_and_history(dir.path(), &r).1.edges;
            r.close().unwrap();
            edges
        };
        let b = Bounds {
            cohorts: 2,
            controls: 0,
            ..TINY
        };
        let edges = counted(&b);
        assert!(edges > SETUP_EDGES);

        // one edge under what the cohorts hold: refused after the cohorts, none after
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("f"), dir.path().join("g"));
        let mut events = Vec::new();
        let over = Bounds {
            edge_budget: edges - 1,
            ..b
        };
        let err = generate(&full, &genesis, &over, |e| events.push(e)).unwrap_err();
        assert_eq!(
            err,
            format!(
                "sync perf input: the canon history holds {edges} graph edges after the cohorts, past the budget of {} (the stream limit is {MAX_EDGES}); use fewer cohorts",
                edges - 1
            )
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Write { .. } | Event::Propose { .. })),
            "no repeated landing was made"
        );
        let cohort_lands = events
            .iter()
            .filter(|e| matches!(e, Event::Land { .. }))
            .count() as u64;
        assert_eq!(
            cohort_lands,
            1 + 2 * SMALL_SHAPE.landings(),
            "the setup and the cohorts"
        );
        assert!(!full.exists(), "no full dump was written");

        // the budget itself passes the count after the cohorts, and the run is made
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("f"), dir.path().join("g"));
        let at = Bounds {
            edge_budget: edges + REPEATED_EDGES * 20,
            ..b
        };
        let facts = generate(&full, &genesis, &at, |_| {}).unwrap();
        assert!(facts.repeated_landings >= 1);
        assert!(full.exists());
        assert_eq!(
            facts.history_edges,
            edges + REPEATED_EDGES * facts.repeated_landings,
            "the facts carry the edges counted"
        );
        assert_eq!(facts.json()["history_edges"], facts.history_edges);

        // the budget holds at the end too: past it after the repeated landings, refused before
        // the dump is written
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("f"), dir.path().join("g"));
        let tight = Bounds {
            edge_budget: edges,
            ..b
        };
        let err = generate(&full, &genesis, &tight, |_| {}).unwrap_err();
        assert!(
            err.contains("graph edges after the repeated landings, past the budget"),
            "{err}"
        );
        assert!(!full.exists());

        // the log passing its upper bound with the cohorts alone is refused before any repeat
        let dir = tempfile::tempdir().unwrap();
        let (full, genesis) = (dir.path().join("f"), dir.path().join("g"));
        let mut events = Vec::new();
        let heavy = Bounds { high: 1_000, ..b };
        let err = generate(&full, &genesis, &heavy, |e| events.push(e)).unwrap_err();
        assert!(
            err.starts_with("sync perf input ended past 1000 log bytes with its cohorts alone"),
            "{err}"
        );
        assert!(!events.iter().any(|e| matches!(e, Event::Write { .. })));
    }

    /// The census of the frozen input, for the orchestrator to run on the bench after it has
    /// generated the release input: `RDY_QA_SYNC_DUMP` names the frozen full dump. It loads a
    /// copy into a temporary directory, builds the tension set from nothing and prints V, E, H,
    /// C, their ratios, the restating fraction and the drifts, as JSON. Read-only on the dump.
    #[test]
    #[ignore]
    fn r6906_census_of_the_frozen_input() {
        let dump = std::env::var(ENV_DUMP).expect("RDY_QA_SYNC_DUMP");
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        rdy_engine::load::load(Path::new(&dump), &project).expect("load the frozen dump");
        let r = Rdy::open(&project).unwrap();
        let got = census(&r);
        r.close().unwrap();
        println!("{}", serde_json::to_string_pretty(&got.json()).unwrap());
    }
}
