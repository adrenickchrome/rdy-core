//! cost1: the six-call first-run MCP session (session, overview, read, brief, write, propose)
//! measured in UTF-8 bytes of each result's text, on a disposable store that holds the imported
//! and landed `fixtures/pattern-matching` corpus. `fixtures/ae3-before.json` freezes the counts
//! of the binary at [`BASE`], before any change to the MCP surface. The listing (`tools/list`
//! and the server instructions) is counted apart and is not part of the six calls' sum.
//!
//! A run that answers with an error, an empty result or text that is not minified JSON is refused.
//! A run at the base binary (`RDY_QA_COST_AT_BASE=1`) whose counts differ from the frozen file is
//! refused too. Bless the file, at the base binary only, with `RDY_QA_BLESS=1
//! RDY_QA_COST_AT_BASE=1 cargo test -p rdy-qa --release --test mcp cost1_the_frozen_baseline`; a
//! mismatch prints the measured report, for a run whose files do not come back.
use rdy_engine::Rdy;
use rdy_qa::fixtures::{approver, land};
use rdy_qa::golden::FIXTURE_DIR;
use rdy_qa::mcp::{McpClient, Reply};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The commit whose binary the frozen counts describe.
const BASE: &str = "80c46b660ceb886b1f26280d8141fe9d1835efe1";
/// The tools the session calls, in order.
const CALLS: [&str; 6] = [
    "rdy_session",
    "rdy_overview",
    "rdy_read",
    "rdy_brief",
    "rdy_write",
    "rdy_propose",
];
/// The doc the session reads (`golden::Ids::spec_doc`).
const READ_ID: &str = "d-8PBD5";
/// The block the session briefs on and rewrites (`golden::Ids::guards_prose`).
const EDIT_ID: &str = "p-Q4N8W";
const EDIT_BODY: &str =
    "Patterns say what the subject must look like. A guard holds what no pattern can say.";
const PROPOSAL_TITLE: &str = "Tighten the guard prose";
/// Readiness needs a plain-words summary; without one the proposal cannot land.
const PROPOSAL_SUMMARY: &str =
    "Tighten the guard prose so it states what patterns and guards each express.";
/// A hang guard for one call.
const CALL_DEADLINE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CallCost {
    tool: String,
    bytes: usize,
    ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CostReport {
    /// The commit of the binary measured.
    base: String,
    /// The corpus imported and landed, relative to the crate.
    corpus: String,
    /// SHA-256 over the corpus's relative paths and bytes, in path order.
    corpus_sha256: String,
    /// The six calls, in order.
    calls: Vec<CallCost>,
    /// The six calls' bytes, summed.
    total_bytes: usize,
    /// The `tools/list` result's tools as minified JSON: counted apart from the calls.
    tools_list_bytes: usize,
    /// The tool descriptions alone, summed: counted apart from the calls.
    descriptions_bytes: usize,
    /// The server instructions: counted apart from the calls.
    instructions_bytes: usize,
}

fn corpus_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.expect("a corpus entry").path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            corpus_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// The corpus's hash: every file's relative path and bytes, in path order.
fn corpus_sha256() -> String {
    let root = Path::new(FIXTURE_DIR);
    let mut files = vec![];
    corpus_files(root, &mut files);
    assert!(!files.is_empty(), "the corpus {FIXTURE_DIR} is empty");
    let mut h = Sha256::new();
    for f in files {
        let rel = f
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(&f).unwrap();
        h.update((rel.len() as u64).to_le_bytes());
        h.update(rel.as_bytes());
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A disposable store with the corpus imported and landed, closed so a server can open it. No
/// live project is read or written.
fn store() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    drop(Rdy::init(dir.path(), "rdy-standard").expect("init"));
    let mut r = Rdy::open(dir.path()).expect("open");
    r.import(&approver(), "import", Path::new(FIXTURE_DIR))
        .expect("the corpus imports");
    land(&mut r, "import").expect("land the corpus");
    r.close().expect("close the store");
    dir
}

/// One call with the text exactly as the server sent it (`content[0].text`).
fn call_text(c: &mut McpClient, tool: &str, args: Value) -> (Reply, String) {
    let args = c.prepare(tool, args, None);
    let id = c.next_id();
    c.send_raw(
        &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}})
            .to_string(),
    );
    let v = c.recv(id, CALL_DEADLINE);
    if let Some(e) = v.get("error") {
        panic!("{tool} failed at the protocol level: {e}");
    }
    let text = v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool} has no text: {v}"))
        .to_string();
    let body: Value = serde_json::from_str(&text).unwrap_or(Value::String(text.clone()));
    let reply = if v["result"]["isError"] == json!(true) {
        Reply::ToolError(body)
    } else {
        Reply::Ok(body)
    };
    c.observe(tool, &args, None, &reply);
    (reply, text)
}

/// The six calls' `(tool, text, ok)`, in order, each payload as the first task makes it.
fn script(c: &mut McpClient) -> Vec<(String, String, bool)> {
    let mut out = vec![];
    let mut step = |c: &mut McpClient, tool: &str, args: Value| -> Value {
        let (reply, text) = call_text(c, tool, args);
        let ok = reply.is_ok();
        let v = serde_json::from_str(&text).unwrap_or(Value::Null);
        out.push((tool.to_string(), text, ok));
        v
    };
    step(
        c,
        "rdy_session",
        json!({"actor": "agent:cost", "run": "cost-1", "role": "writer"}),
    );
    step(c, "rdy_overview", json!({}));
    step(c, "rdy_read", json!({"id": READ_ID}));
    let b = step(c, "rdy_brief", json!({"ids": [EDIT_ID]}));
    let base = b["base"]["blocks"]
        .as_array()
        .and_then(|bs| bs.iter().find(|x| x["id"] == EDIT_ID))
        .map(|x| x["version"].clone())
        .unwrap_or_else(|| panic!("the briefing does not cover {EDIT_ID}: {b}"));
    let token = b["base"]["token"].clone();
    assert!(token.is_string(), "the briefing returns no token: {b}");
    step(
        c,
        "rdy_write",
        json!({"ops": [{"op": "update", "id": EDIT_ID, "base": base, "body": EDIT_BODY}], "brief": token}),
    );
    step(
        c,
        "rdy_propose",
        json!({"title": PROPOSAL_TITLE, "summary": PROPOSAL_SUMMARY}),
    );
    out
}

/// Runs the session on a fresh store and counts it, checking each result as it goes.
fn measure() -> CostReport {
    let dir = store();
    let mut c = McpClient::start(dir.path());
    let instructions_bytes = c.initialize_result()["result"]["instructions"]
        .as_str()
        .map_or(0, str::len);
    let tools = c.tools();
    let tools_list_bytes = serde_json::to_string(&tools).expect("tools").len();
    let descriptions_bytes = tools
        .iter()
        .filter_map(|t| t["description"].as_str())
        .map(str::len)
        .sum();
    let results = script(&mut c);
    let tools_called: Vec<&str> = results.iter().map(|(t, _, _)| t.as_str()).collect();
    assert_eq!(tools_called, CALLS.to_vec());
    let mut calls = vec![];
    for (tool, text, ok) in &results {
        assert!(*ok, "{tool} did not succeed: {text}");
        let v: Value = serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("{tool} is not JSON: {e}: {text}"));
        assert!(
            v.as_object().is_some_and(|o| !o.is_empty()),
            "{tool} has no content: {text}"
        );
        assert_eq!(*text, v.to_string(), "{tool} is not minified JSON");
        calls.push(CallCost {
            tool: tool.clone(),
            bytes: text.len(),
            ok: *ok,
        });
    }
    let by = |tool: &str| -> Value {
        let t = &results.iter().find(|(n, _, _)| n == tool).unwrap().1;
        serde_json::from_str(t).unwrap()
    };
    // meaningful, not merely successful
    assert!(
        by("rdy_session")["view"].is_string(),
        "{}",
        by("rdy_session")
    );
    assert!(
        by("rdy_overview")["tree"].is_array(),
        "{}",
        by("rdy_overview")
    );
    assert_eq!(by("rdy_read")["id"], READ_ID, "{}", by("rdy_read"));
    assert!(by("rdy_brief")["base"]["blocks"].is_array());
    assert!(
        by("rdy_write")["versions"].is_object() || by("rdy_write")["created"].is_object(),
        "{}",
        by("rdy_write")
    );
    let proposal = by("rdy_propose");
    assert!(
        proposal["ref"]
            .as_str()
            .is_some_and(|r| r.starts_with("P-")),
        "{proposal}"
    );
    assert!(
        proposal["id"].as_str().is_some_and(|i| !i.is_empty()),
        "{proposal}"
    );
    assert_eq!(proposal["ready"], true, "{proposal}");
    let issues = proposal["issues"]
        .as_array()
        .unwrap_or_else(|| panic!("no issues array: {proposal}"));
    assert!(
        issues.iter().all(|i| i["severity"] != "error"),
        "{proposal}"
    );
    let total_bytes = calls.iter().map(|c| c.bytes).sum();
    CostReport {
        base: BASE.into(),
        corpus: "fixtures/pattern-matching".into(),
        corpus_sha256: corpus_sha256(),
        calls,
        total_bytes,
        tools_list_bytes,
        descriptions_bytes,
        instructions_bytes,
    }
}

fn frozen_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/ae3-before.json")
}

#[test]
fn cost1_the_first_run_answers_every_call_and_the_measure_repeats() {
    let a = measure();
    let b = measure();
    assert_eq!(a, b, "two runs on two fresh stores count the same bytes");
    assert_eq!(
        a.total_bytes,
        a.calls.iter().map(|c| c.bytes).sum::<usize>()
    );
    assert!(a.tools_list_bytes > a.descriptions_bytes && a.descriptions_bytes > 0);
    assert!(a.instructions_bytes > 0);
}

/// The frozen counts are the base binary's. Set `RDY_QA_COST_AT_BASE=1` with `RDY_BIN` at [`BASE`]
/// to hold the measure to them byte for byte; any other binary is held to what cannot change
/// with it: the base, the corpus, the six calls and the sum.
#[test]
fn cost1_the_frozen_baseline_is_what_the_base_binary_counts() {
    let now = measure();
    if std::env::var_os("RDY_QA_BLESS").is_some() {
        let text = serde_json::to_string_pretty(&now).unwrap() + "\n";
        std::fs::write(frozen_path(), text).expect("write the baseline");
    }
    let text = std::fs::read_to_string(frozen_path()).expect("fixtures/ae3-before.json");
    let frozen: CostReport = serde_json::from_str(&text).expect("the baseline parses");
    assert_eq!(frozen.base, BASE);
    assert_eq!(frozen.corpus, now.corpus);
    assert_eq!(frozen.corpus_sha256, now.corpus_sha256, "the corpus moved");
    let tools = |r: &CostReport| r.calls.iter().map(|c| c.tool.clone()).collect::<Vec<_>>();
    assert_eq!(tools(&frozen), tools(&now));
    assert!(frozen.calls.iter().all(|c| c.ok && c.bytes > 0));
    assert_eq!(
        frozen.total_bytes,
        frozen.calls.iter().map(|c| c.bytes).sum::<usize>()
    );
    if std::env::var_os("RDY_QA_COST_AT_BASE").is_some() {
        assert_eq!(
            now,
            frozen,
            "the six calls' bytes differ from the frozen baseline; measured:\n{}",
            serde_json::to_string_pretty(&now).unwrap()
        );
    }
}

/// One count before and after the change to the MCP surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Pair {
    before: usize,
    after: usize,
}

/// One call's count before and after.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CallPair {
    tool: String,
    before: usize,
    after: usize,
    ok: bool,
}

/// cost3: the six calls of [`CostReport`], paired with the frozen counts of `ae3-before.json`.
/// `fixtures/ae3-after.json` pins the pairs. The listing is counted apart and gates nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AfterReport {
    /// The commit whose binary the `before` counts describe.
    before_base: String,
    corpus: String,
    corpus_sha256: String,
    /// The six calls, in order.
    calls: Vec<CallPair>,
    /// The six calls' bytes, summed.
    total: Pair,
    /// The session-led run: `after` is the six calls without `rdy_overview`, which the session
    /// now carries; `before` is the baseline's six calls, which had to make that call.
    session_led: Pair,
    /// `after` as a share of the baseline's six-call total, in thousandths, rounded down.
    total_permille: usize,
    session_led_permille: usize,
    /// `rdy_read`'s `after` as a share of its `before`, in thousandths, rounded down.
    read_permille: usize,
    tools_list_bytes: Pair,
    descriptions_bytes: Pair,
    instructions_bytes: Pair,
}

fn bytes_of(r: &CostReport, tool: &str) -> usize {
    r.calls
        .iter()
        .find(|c| c.tool == tool)
        .unwrap_or_else(|| panic!("{tool} is not among the calls"))
        .bytes
}

fn after_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/ae3-after.json")
}

fn pair_up(before: &CostReport, now: &CostReport) -> AfterReport {
    assert_eq!(before.base, BASE);
    assert_eq!(before.corpus, now.corpus);
    assert_eq!(
        before.corpus_sha256, now.corpus_sha256,
        "the corpus moved since the baseline"
    );
    let tools = |r: &CostReport| r.calls.iter().map(|c| c.tool.clone()).collect::<Vec<_>>();
    assert_eq!(tools(before), tools(now));
    let calls: Vec<CallPair> = before
        .calls
        .iter()
        .zip(&now.calls)
        .map(|(b, a)| CallPair {
            tool: b.tool.clone(),
            before: b.bytes,
            after: a.bytes,
            ok: b.ok && a.ok,
        })
        .collect();
    let led = |r: &CostReport| r.total_bytes - bytes_of(r, "rdy_overview");
    let permille = |n: usize, of: usize| n * 1000 / of;
    AfterReport {
        before_base: before.base.clone(),
        corpus: now.corpus.clone(),
        corpus_sha256: now.corpus_sha256.clone(),
        calls,
        total: Pair {
            before: before.total_bytes,
            after: now.total_bytes,
        },
        session_led: Pair {
            before: before.total_bytes,
            after: led(now),
        },
        total_permille: permille(now.total_bytes, before.total_bytes),
        session_led_permille: permille(led(now), before.total_bytes),
        read_permille: permille(bytes_of(now, "rdy_read"), bytes_of(before, "rdy_read")),
        tools_list_bytes: Pair {
            before: before.tools_list_bytes,
            after: now.tools_list_bytes,
        },
        descriptions_bytes: Pair {
            before: before.descriptions_bytes,
            after: now.descriptions_bytes,
        },
        instructions_bytes: Pair {
            before: before.instructions_bytes,
            after: now.instructions_bytes,
        },
    }
}

/// The frozen counts, as the base binary made them; the file is never written here.
fn frozen_before() -> CostReport {
    let text = std::fs::read_to_string(frozen_path()).expect("fixtures/ae3-before.json");
    serde_json::from_str(&text).expect("the baseline parses")
}

/// cost3 (D-S033V): the first-run session, replayed unchanged on this binary, costs what the
/// six calls of `ae3-before.json` cost less the cut. The bounds are for this corpus, bare
/// `fixtures/pattern-matching`: its overview is two levels and already under 1,000 tokens, so
/// the cut is in `rdy_read` and in leaving out the overview the session already carries
/// (`rdy_session` returns it, as D-S033V says). The six calls are at most 65% of the baseline,
/// the session-led calls at most 50%; `rdy_read` and `rdy_overview` answer within 1,000 tokens,
/// `rdy_read` in at most 30% of its baseline bytes and `rdy_overview` in no more than its
/// baseline; the session carries at least the overview. The counts must also be exactly those of
/// `fixtures/ae3-after.json`. Write that file, from the binary under test, with
/// `RDY_QA_BLESS_AFTER=1 cargo test -p rdy-qa --release --test mcp cost3_`.
#[test]
fn cost3_the_first_run_session_costs_less_than_the_baseline() {
    let before = frozen_before();
    let now = measure();
    let after = pair_up(&before, &now);
    let shown = serde_json::to_string_pretty(&after).unwrap();
    assert!(
        after
            .calls
            .iter()
            .all(|c| c.ok && c.before > 0 && c.after > 0)
    );
    let (total, led) = (after.total, after.session_led);
    assert!(
        total.after * 100 <= total.before * 65,
        "the six calls: {} of {} bytes; measured:\n{shown}",
        total.after,
        total.before
    );
    assert!(
        led.after * 100 <= total.before * 50,
        "the calls without rdy_overview: {} of {} bytes; measured:\n{shown}",
        led.after,
        total.before
    );
    let read = bytes_of(&now, "rdy_read");
    assert!(read / 4 <= 1000, "rdy_read: {read} bytes");
    assert!(
        read * 100 <= bytes_of(&before, "rdy_read") * 30,
        "rdy_read: {read} of {} bytes",
        bytes_of(&before, "rdy_read")
    );
    let overview = bytes_of(&now, "rdy_overview");
    assert!(overview / 4 <= 1000, "rdy_overview: {overview} bytes");
    assert!(
        overview <= bytes_of(&before, "rdy_overview"),
        "rdy_overview grew: {overview} bytes"
    );
    assert!(
        bytes_of(&now, "rdy_session") >= overview,
        "the session carries the overview"
    );
    if std::env::var_os("RDY_QA_BLESS_AFTER").is_some() {
        std::fs::write(after_path(), shown.clone() + "\n").expect("write the paired counts");
    }
    let text = std::fs::read_to_string(after_path()).expect("fixtures/ae3-after.json");
    let pinned: AfterReport = serde_json::from_str(&text).expect("the paired counts parse");
    assert_eq!(
        pinned, after,
        "the counts differ from fixtures/ae3-after.json; measured:\n{shown}"
    );
}

/// cost2: every MCP read answers within 1,000 tokens unless `max_tokens` says otherwise
/// (D-S033V). The tools run in this process on a `Local` engine, on a store whose reads all
/// outgrow 1,000 tokens (4 bytes a token). The expected default is written out here, not read
/// from the product.
mod read_default {
    use super::*;
    use rdy_engine::RdyError;
    use rdy_engine::engine::Local;
    use rdy_mcp::search_tools::rdy_search;
    use rdy_mcp::tools::{
        McpState, rdy_brief, rdy_context, rdy_diff, rdy_impact, rdy_overview, rdy_query, rdy_read,
        rdy_session, rdy_suspects,
    };
    use rdy_mcp::view_tools::{rdy_log, rdy_view};
    use rdy_qa::fixtures::{project, write};
    use std::sync::Arc;

    const DEFAULT: usize = 1000;
    const LIMIT: usize = 100_000;
    const QUERY: &str = "runs long enough";

    fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
        serde_json::from_value(v).unwrap()
    }

    /// The tokens of a reply as the server counts them: its minified JSON, four bytes a token.
    fn tokens(v: &Value) -> usize {
        v.to_string().len() / 4
    }

    struct Big {
        _dir: tempfile::TempDir,
        st: McpState,
        doc: String,
        term: String,
    }

    /// Doc `big` holds a term and 150 claims that cite it, with Unicode text; 120 page docs sit
    /// beside it; 60 more claims land one at a time. All landed. Then the agent's view `rb-1`
    /// changes the term (every claim is suspect there) and adds 60 claims in 60 changes, and the
    /// agent opens 80 views of its own.
    fn big() -> Big {
        let (dir, mut r) = project();
        let mut ops = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "big", "title": "Big", "doc_type": "page"}}),
            json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Claims"}}),
            json!({"op": "create", "type": "term", "id": "$t", "parent": "$s", "fields": {"name": "Ledger"}, "body": "Where balances live."}),
        ];
        for i in 0..150 {
            ops.push(json!({"op": "create", "type": "claim", "id": format!("$c{i}"), "parent": "$s",
                "body": format!("Claim {i} uses the {{{{$t}}}} in a sentence that runs long enough: café, 日本語, 🙂.")}));
        }
        for i in 0..120 {
            ops.push(json!({"op": "create", "type": "doc",
                "fields": {"name": format!("page-{i}"), "title": format!("Page number {i} with a longer title"), "doc_type": "page"}}));
        }
        let w = write(&mut r, "seed", Value::Array(ops)).unwrap();
        let (doc, section, term) = (
            w.created["$d"].clone(),
            w.created["$s"].clone(),
            w.created["$t"].clone(),
        );
        land(&mut r, "seed").unwrap();
        for i in 0..60 {
            let view = format!("l{i}");
            write(
                &mut r,
                &view,
                json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Landed claim {i}.")}]),
            )
            .unwrap();
            land(&mut r, &view).unwrap();
        }
        write(
            &mut r,
            "rb-1",
            json!([{"op": "update", "id": term, "body": "Where balances live, by account."}]),
        )
        .unwrap();
        for i in 0..60 {
            write(
                &mut r,
                "rb-1",
                json!([{"op": "create", "type": "claim", "parent": section,
                    "body": format!("View claim {i} cites the {{{{{term}}}}} again.")}]),
            )
            .unwrap();
        }
        let mut st = McpState::new(Arc::new(Local::new(r)));
        rdy_session(
            &mut st,
            p(json!({"actor": "agent:cost2", "run": "c2", "role": "writer", "view": "rb-1"})),
        )
        .unwrap();
        for i in 0..80 {
            rdy_view(
                &mut st,
                p(json!({"op": "create", "name": format!("v-{i}")})),
            )
            .unwrap();
        }
        Big {
            _dir: dir,
            st,
            doc,
            term,
        }
    }

    fn call(st: &mut McpState, tool: &str, args: Value) -> Result<Value, RdyError> {
        match tool {
            "rdy_overview" => rdy_overview(st, p(args)),
            "rdy_read" => rdy_read(st, p(args)),
            "rdy_context" => rdy_context(st, p(args)),
            "rdy_impact" => rdy_impact(st, p(args)),
            "rdy_suspects" => rdy_suspects(st, p(args)),
            "rdy_search" => rdy_search(st, p(args)),
            "rdy_log" => rdy_log(st, p(args)),
            t if t.starts_with("rdy_view") => rdy_view(st, p(args)),
            other => panic!("{other} is not a read"),
        }
    }

    /// The reads of the first task's list, with their arguments and whether the store gives
    /// them more than 1,000 tokens to say (`rdy_view show` of one view has little to cut).
    fn reads(b: &Big) -> Vec<(&'static str, bool, Value)> {
        vec![
            ("rdy_overview", true, json!({})),
            ("rdy_read", true, json!({"id": b.doc})),
            ("rdy_context", true, json!({"id": b.term})),
            ("rdy_impact", true, json!({"id": b.term})),
            ("rdy_suspects", true, json!({})),
            ("rdy_search", true, json!({"query": QUERY})),
            ("rdy_log", true, json!({})),
            ("rdy_view list", true, json!({"op": "list"})),
            (
                "rdy_view show",
                false,
                json!({"op": "show", "view": "rb-1"}),
            ),
            (
                "rdy_view compare",
                true,
                json!({"op": "compare", "a": "canon", "b": "rb-1"}),
            ),
        ]
    }

    fn with_max(mut args: Value, max: Option<usize>) -> Value {
        if let Some(n) = max {
            args["max_tokens"] = json!(n);
        }
        args
    }

    fn run(b: &mut Big, max: Option<usize>) -> Vec<(&'static str, bool, Value)> {
        reads(b)
            .into_iter()
            .map(|(tool, cuts, args)| {
                let name = tool.split(' ').next().unwrap();
                let v = call(&mut b.st, name, with_max(args, max))
                    .unwrap_or_else(|e| panic!("{tool} {max:?}: {e:?}"));
                (tool, cuts, v)
            })
            .collect()
    }

    #[test]
    fn cost2_an_omitted_budget_is_an_explicit_1000_on_every_read() {
        let mut b = big();
        let omitted = run(&mut b, None);
        let thousand = run(&mut b, Some(DEFAULT));
        let more = run(&mut b, Some(4000));
        for (((tool, cuts, o), (_, _, t)), (_, _, m)) in omitted.iter().zip(&thousand).zip(&more) {
            assert_eq!(o, t, "{tool}: omitted is not explicit {DEFAULT}");
            if *cuts {
                assert!(
                    tokens(m) > tokens(t),
                    "{tool}: the store is too small to cut at {DEFAULT}: {} then {} tokens",
                    tokens(t),
                    tokens(m)
                );
            }
        }
        // a cut that is whole: these three answer within the budget they were given (a search
        // counts its entries and not its envelope, so it may run a few tokens over)
        for (tool, _, v) in &omitted {
            if ["rdy_read", "rdy_suspects", "rdy_log"].contains(tool) {
                assert!(tokens(v) <= DEFAULT, "{tool}: {} tokens", tokens(v));
            }
        }
    }

    #[test]
    fn cost2_an_explicit_budget_reads_more_up_to_the_limit_and_no_further() {
        let mut b = big();
        let top = run(&mut b, Some(LIMIT));
        let default = run(&mut b, None);
        for ((tool, cuts, big), (_, _, small)) in top.iter().zip(&default) {
            if *cuts {
                assert!(tokens(big) > tokens(small), "{tool}");
            }
        }
        for (tool, _, args) in reads(&b) {
            let name = tool.split(' ').next().unwrap();
            let e = call(&mut b.st, name, with_max(args, Some(LIMIT + 1))).unwrap_err();
            assert_eq!(e.code, "E_LIMIT", "{tool}: {e:?}");
        }
    }

    #[test]
    fn cost2_a_read_continues_on_the_default_and_reassembles_without_loss() {
        let mut b = big();
        let doc = b.doc.clone();
        let full = rdy_read(&mut b.st, p(json!({"id": doc, "max_tokens": LIMIT}))).unwrap();
        assert!(full.get("next").is_none(), "{full}");
        let want = full["text"].as_str().unwrap().to_string();
        for needle in ["café", "日本語", "🙂"] {
            assert!(want.contains(needle), "{needle}");
        }
        let mut page = rdy_read(&mut b.st, p(json!({"id": doc}))).unwrap();
        let (mut texts, mut pages) = (vec![], 0);
        loop {
            assert!(
                tokens(&page) <= DEFAULT,
                "page {pages}: {} tokens",
                tokens(&page)
            );
            texts.push(page["text"].as_str().unwrap().to_string());
            pages += 1;
            assert!(pages < 500, "the pages do not end");
            let Some(next) = page.get("next").and_then(Value::as_str).map(str::to_string) else {
                break;
            };
            page = rdy_read(&mut b.st, p(json!({"page": next}))).unwrap();
        }
        assert!(pages > 3, "{pages} pages");
        assert_eq!(texts.join("\n"), want, "the pages lose or repeat text");
        // a continuation that names a budget keeps it
        let first = rdy_read(&mut b.st, p(json!({"id": doc}))).unwrap();
        let next = first["next"].as_str().unwrap().to_string();
        let rest = rdy_read(&mut b.st, p(json!({"page": next, "max_tokens": LIMIT}))).unwrap();
        assert!(rest.get("next").is_none(), "{rest}");
        assert!(tokens(&rest) > DEFAULT);
    }

    #[test]
    fn cost2_suspects_and_search_continue_on_the_default() {
        let mut b = big();
        // suspects
        let full = rdy_suspects(&mut b.st, p(json!({"max_tokens": LIMIT}))).unwrap();
        let want = full["items"].as_array().unwrap().clone();
        assert!(want.len() > 20, "{} suspects", want.len());
        let mut page = rdy_suspects(&mut b.st, p(json!({}))).unwrap();
        let (mut got, mut pages) = (vec![], 0);
        loop {
            assert!(tokens(&page) <= DEFAULT, "{} tokens", tokens(&page));
            got.extend(page["items"].as_array().unwrap().clone());
            pages += 1;
            assert!(pages < 500);
            let Some(next) = page.get("next").and_then(Value::as_str).map(str::to_string) else {
                break;
            };
            page = rdy_suspects(&mut b.st, p(json!({"page": next}))).unwrap();
        }
        assert!(pages > 1);
        assert_eq!(got, want);
        // search
        let full = rdy_search(&mut b.st, p(json!({"query": QUERY, "max_tokens": LIMIT}))).unwrap();
        let ids = |v: &Value| -> Vec<Value> {
            v["matches"]
                .as_array()
                .unwrap_or_else(|| panic!("no matches: {v}"))
                .iter()
                .map(|m| m["id"].clone())
                .collect()
        };
        let want = ids(&full);
        assert!(want.len() > 20, "{} hits", want.len());
        let mut page = rdy_search(&mut b.st, p(json!({"query": QUERY}))).unwrap();
        let (mut got, mut pages) = (vec![], 0);
        loop {
            // a search counts its entries and not its envelope: within 5% of the budget
            assert!(
                tokens(&page) <= DEFAULT + DEFAULT / 20,
                "{} tokens",
                tokens(&page)
            );
            got.extend(ids(&page));
            pages += 1;
            assert!(pages < 500);
            let Some(next) = page.get("next").and_then(Value::as_str).map(str::to_string) else {
                break;
            };
            page = rdy_search(&mut b.st, p(json!({"query": QUERY, "page": next}))).unwrap();
        }
        assert!(pages > 1);
        assert_eq!(got, want);
    }

    /// Guards: the briefing, the diff and the query keep the defaults their own specs give.
    #[test]
    fn cost2_a_briefing_a_diff_and_a_query_keep_their_own_defaults() {
        let mut b = big();
        let brief = rdy_brief(&mut b.st, p(json!({"path": "big"}))).unwrap();
        assert!(tokens(&brief) > DEFAULT, "{} tokens", tokens(&brief));
        let diff = rdy_diff(&mut b.st, p(json!({"from": "canon", "to": "rb-1"}))).unwrap();
        let diff4 = rdy_diff(
            &mut b.st,
            p(json!({"from": "canon", "to": "rb-1", "max_tokens": 4000})),
        )
        .unwrap();
        assert!(tokens(&diff) > DEFAULT, "{} tokens", tokens(&diff));
        assert_eq!(diff, diff4);
        let q = rdy_query(&mut b.st, p(json!({"filter": "type = claim"}))).unwrap();
        let q4 = rdy_query(
            &mut b.st,
            p(json!({"filter": "type = claim", "max_tokens": 4000})),
        )
        .unwrap();
        assert!(tokens(&q) > DEFAULT, "{} tokens", tokens(&q));
        assert_eq!(q, q4);
    }

    /// The first-run session's two reads, on the binary under test: the read is cut to the
    /// default, and the overview does not grow.
    #[test]
    fn cost2_the_first_run_read_fits_the_default() {
        let now = measure();
        let text = std::fs::read_to_string(frozen_path()).expect("fixtures/ae3-before.json");
        let frozen: CostReport = serde_json::from_str(&text).expect("the baseline parses");
        let bytes =
            |r: &CostReport, tool: &str| r.calls.iter().find(|c| c.tool == tool).unwrap().bytes;
        assert!(
            bytes(&frozen, "rdy_read") / 4 > DEFAULT,
            "the baseline read was over the default"
        );
        assert!(
            bytes(&now, "rdy_read") / 4 <= DEFAULT,
            "rdy_read: {} bytes",
            bytes(&now, "rdy_read")
        );
        assert!(bytes(&now, "rdy_overview") <= bytes(&frozen, "rdy_overview"));
    }
}

/// ovd1 and sesov1: `rdy_overview` returns two levels of the tree and takes `path` and `depth`;
/// `rdy_session` returns the same overview (D-S033V). The parameters are written as JSON, so the
/// tests state the contract and not the types behind it.
mod overview_depth {
    use super::*;
    use rdy_engine::RdyError;
    use rdy_engine::engine::Local;
    use rdy_mcp::tools::{DaemonBuildWarning, McpState, rdy_overview, rdy_session, rdy_write};
    use rdy_qa::fixtures::{project, write};
    use std::sync::Arc;

    const DEFAULT: usize = 1000;

    fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
        serde_json::from_value(v).unwrap()
    }

    fn tokens(v: &Value) -> usize {
        v.to_string().len() / 4
    }

    struct Nested {
        _dir: tempfile::TempDir,
        st: McpState,
        /// The ids of folder `a/b`, of doc `a/b/c/leaf` (key `leaf-key`) and of a term in `top`.
        b: String,
        leaf: String,
        term: String,
    }

    /// Doc `top` with a term; folders a, a/b, a/b/c; doc a/b/c/leaf with the key `leaf-key`.
    /// Landed; a writer session in view `ov-1`.
    fn nested() -> Nested {
        let (dir, mut r) = project();
        let w = write(
            &mut r,
            "work",
            json!([
                {"op": "create", "type": "doc", "id": "$top", "fields": {"name": "top", "title": "Top", "doc_type": "page"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$top", "fields": {"title": "Terms"}},
                {"op": "create", "type": "term", "id": "$term", "parent": "$s", "fields": {"name": "Ledger"}, "body": "Where balances live."},
                {"op": "create", "type": "folder", "id": "$a", "fields": {"name": "a"}},
                {"op": "create", "type": "folder", "id": "$b", "parent": "$a", "fields": {"name": "b"}},
                {"op": "create", "type": "folder", "id": "$c", "parent": "$b", "fields": {"name": "c"}},
                {"op": "create", "type": "doc", "id": "$leaf", "parent": "$c", "fields": {"name": "leaf", "key": "leaf-key", "title": "Leaf", "doc_type": "page"}}
            ]),
        )
        .unwrap();
        let id = |k: &str| w.created[k].to_string();
        let (b, leaf, term) = (id("$b"), id("$leaf"), id("$term"));
        land(&mut r, "work").unwrap();
        let mut st = McpState::new(Arc::new(Local::new(r)));
        rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-1", "role": "writer"})),
        )
        .unwrap();
        Nested {
            _dir: dir,
            st,
            b,
            leaf,
            term,
        }
    }

    fn node<'a>(tree: &'a Value, path: &str) -> &'a Value {
        fn find<'a>(ns: &'a Value, path: &str) -> Option<&'a Value> {
            ns.as_array()?.iter().find_map(|n| {
                if n["path"] == path {
                    Some(n)
                } else {
                    find(&n["children"], path)
                }
            })
        }
        find(tree, path).unwrap_or_else(|| panic!("no node {path} in {tree}"))
    }

    fn overview(n: &mut Nested, args: Value) -> Result<Value, RdyError> {
        rdy_overview(&mut n.st, p(args))
    }

    #[test]
    fn ovd1_the_tree_holds_two_levels_by_default() {
        let mut n = nested();
        let ov = overview(&mut n, json!({})).unwrap();
        assert_eq!(
            node(&ov["tree"], "a")["children"].as_array().map(Vec::len),
            Some(1)
        );
        let b = node(&ov["tree"], "a/b");
        assert!(b.get("children").is_none(), "{b}");
        assert_eq!(b["collapsed"], 2, "c and leaf are counted: {b}");
        // an omitted depth is two, and the whole tree is still one call away
        assert_eq!(ov, overview(&mut n, json!({"depth": 2})).unwrap());
        let deep = overview(&mut n, json!({"depth": 32})).unwrap();
        assert_eq!(node(&deep["tree"], "a/b/c/leaf")["type"], "doc");
        assert!(node(&deep["tree"], "a/b/c").get("collapsed").is_none());
    }

    #[test]
    fn ovd1_depth_one_is_the_top_level_alone() {
        let mut n = nested();
        let ov = overview(&mut n, json!({"depth": 1})).unwrap();
        let a = node(&ov["tree"], "a");
        assert!(a.get("children").is_none(), "{a}");
        assert_eq!(a["collapsed"], 3, "b, c and leaf: {a}");
    }

    #[test]
    fn ovd1_depth_and_path_open_more() {
        let mut n = nested();
        let ov = overview(&mut n, json!({"depth": 4})).unwrap();
        assert_eq!(node(&ov["tree"], "a/b/c/leaf")["type"], "doc");
        let ov = overview(&mut n, json!({"path": "a/b"})).unwrap();
        let tree = ov["tree"].as_array().unwrap();
        assert_eq!(
            (tree.len(), tree[0]["path"].as_str()),
            (1, Some("a/b")),
            "{ov}"
        );
        let c = node(&ov["tree"], "a/b/c");
        assert!(c.get("children").is_none() && c["collapsed"] == 1, "{c}");
        let ov = overview(&mut n, json!({"path": "a/b", "depth": 1})).unwrap();
        assert!(ov["tree"][0].get("children").is_none(), "{ov}");
        assert_eq!(ov["tree"][0]["collapsed"], 2, "{ov}");
        // the levels count from the root named, not from the top of the project
        let ov = overview(&mut n, json!({"path": "a/b", "depth": 3})).unwrap();
        assert_eq!(node(&ov["tree"], "a/b/c/leaf")["type"], "doc");
    }

    #[test]
    fn ovd1_a_path_is_an_id_a_key_or_a_path() {
        let mut n = nested();
        let by_path = overview(&mut n, json!({"path": "a/b"})).unwrap();
        let b = n.b.trim_matches('"').to_string();
        let by_id = overview(&mut n, json!({"path": b})).unwrap();
        assert_eq!(by_path, by_id);
        let by_key = overview(&mut n, json!({"path": "leaf-key"})).unwrap();
        let by_leaf_path = overview(&mut n, json!({"path": "a/b/c/leaf"})).unwrap();
        assert_eq!(by_key, by_leaf_path);
        let leaf = n.leaf.trim_matches('"').to_string();
        let by_leaf_id = overview(&mut n, json!({"path": leaf})).unwrap();
        assert_eq!(by_key, by_leaf_id);
        assert_eq!(by_key["tree"][0]["path"], "a/b/c/leaf", "{by_key}");
    }

    #[test]
    fn ovd1_a_doc_path_returns_the_doc_alone() {
        let mut n = nested();
        let ov = overview(&mut n, json!({"path": "a/b/c/leaf", "depth": 3})).unwrap();
        assert_eq!(ov["tree"].as_array().map(Vec::len), Some(1), "{ov}");
        assert_eq!(ov["tree"][0]["type"], "doc");
        assert!(ov["tree"][0].get("children").is_none());
        assert!(ov["tree"][0].get("collapsed").is_none());
    }

    #[test]
    fn ovd1_a_bad_depth_or_path_is_refused() {
        let mut n = nested();
        let term = n.term.trim_matches('"').to_string();
        for (args, code, word) in [
            (
                json!({"depth": 0}),
                "E_BAD_INPUT",
                "depth must be 1 to 32, not 0",
            ),
            (
                json!({"depth": 33}),
                "E_BAD_INPUT",
                "depth must be 1 to 32, not 33",
            ),
            (json!({"path": "a/nope"}), "E_UNKNOWN_BLOCK", "a/nope"),
            (json!({"path": "d-ZZZZZ"}), "E_UNKNOWN_BLOCK", "d-ZZZZZ"),
            (json!({"path": ""}), "E_BAD_INPUT", "path is empty"),
            (
                json!({"path": term}),
                "E_BAD_INPUT",
                "path names a term, not a folder or doc",
            ),
            // the depth is checked before the path is looked up
            (
                json!({"path": "a/nope", "depth": 0}),
                "E_BAD_INPUT",
                "depth must be 1 to 32",
            ),
        ] {
            let e = overview(&mut n, args.clone()).unwrap_err();
            assert_eq!(e.code, code, "{args}: {e:?}");
            assert!(e.message.contains(word), "{args}: {e:?}");
            assert!(!e.fix.is_empty(), "{args}: a refusal names its fix");
        }
        // a refusal leaves the session and its next read as they were
        assert!(overview(&mut n, json!({})).is_ok());
        // an over-limit budget is still the limit's refusal, whatever the tree asks
        let e = overview(&mut n, json!({"depth": 0, "max_tokens": 100_001})).unwrap_err();
        assert_eq!(e.code, "E_LIMIT");
    }

    #[test]
    fn ovd1_the_path_is_found_in_the_selected_scope() {
        let mut n = nested();
        // `fresh` is in the session's view and not in canon
        rdy_write(
            &mut n.st,
            p(json!({"ops": [{"op": "create", "type": "doc",
                "fields": {"name": "fresh", "title": "Fresh", "doc_type": "page"}}]})),
        )
        .unwrap();
        let own = overview(&mut n, json!({"path": "fresh"})).unwrap();
        assert_eq!(own["tree"][0]["path"], "fresh", "{own}");
        let e = overview(&mut n, json!({"path": "fresh", "scope": "canon"})).unwrap_err();
        assert_eq!(e.code, "E_UNKNOWN_BLOCK", "{e:?}");
        // a folder canon holds opens in canon too
        let canon = overview(&mut n, json!({"path": "a", "scope": "canon", "depth": 3})).unwrap();
        assert_eq!(node(&canon["tree"], "a/b/c")["type"], "folder");
    }

    /// The warning `rdy_overview` carries after its own members is reserved before the tree is
    /// walked: the whole reply, warning included, stays within the budget.
    #[test]
    fn ovd1_the_warning_reserve_is_taken_before_the_tree() {
        let (_dir, mut r) = project();
        let docs: Vec<Value> = (0..300)
            .map(|i| json!({"op": "create", "type": "doc",
                "fields": {"name": format!("doc-{i}"), "title": format!("A document title number {i}"), "doc_type": "page"}}))
            .collect();
        write(&mut r, "work", Value::Array(docs)).unwrap();
        land(&mut r, "work").unwrap();
        let mut st = McpState::new(Arc::new(Local::new(r)));
        rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-w", "role": "reader"})),
        )
        .unwrap();
        let plain = rdy_overview(&mut st, p(json!({"depth": 1}))).unwrap();
        assert!(plain["tree"].as_array().is_some_and(|t| !t.is_empty()));
        assert_eq!(plain["truncated"], true, "300 docs do not fit: {plain}");
        assert!(tokens(&plain) <= DEFAULT, "{} tokens", tokens(&plain));
        let warning = DaemonBuildWarning {
            version: "1.0.0".into(),
            daemon_build: "aaaaaaaa".into(),
            client_build: "bbbbbbbb".into(),
        }
        .to_json();
        let owed = tokens(&warning) + 4;
        st.build_warning_due = Some(warning);
        let held = rdy_overview(&mut st, p(json!({"depth": 1}))).unwrap();
        assert!(
            tokens(&held) + owed <= DEFAULT,
            "{} tokens and {owed} for the warning",
            tokens(&held)
        );
        assert!(
            tokens(&held) < tokens(&plain),
            "the tree gave up room for it"
        );
    }

    #[test]
    fn sesov1_a_session_returns_the_overview_and_keeps_what_it_returned() {
        let mut n = nested();
        let s = rdy_session(
            &mut n.st,
            p(json!({"actor": "agent:ov", "run": "ov-2", "role": "writer", "areas": []})),
        )
        .unwrap();
        let keys: Vec<&str> = s.as_object().unwrap().keys().map(String::as_str).collect();
        for k in ["areas", "overview", "pending", "propose", "role", "view"] {
            assert!(keys.contains(&k), "{k} is missing: {s}");
        }
        assert_eq!(
            (s["view"].as_str(), s["role"].as_str()),
            (Some("ov-2"), Some("writer"))
        );
        assert_eq!(s["areas"], json!([]));
        assert!(s["propose"]["cadence"].is_string(), "{s}");
        assert!(s["pending"]["items"].is_u64(), "{s}");
        assert!(s.get("overview_error").is_none(), "{s}");
        let ov = overview(&mut n, json!({})).unwrap();
        assert_eq!(
            s["overview"], ov,
            "the session carries rdy_overview at its defaults"
        );
        assert_eq!(
            s["overview"]["session"],
            json!({"actor": "agent:ov", "view": "ov-2"})
        );
        // a node of the second level is there, one of the third is counted
        assert_eq!(node(&s["overview"]["tree"], "a/b")["collapsed"], 2);
    }

    #[test]
    fn sesov1_the_session_overview_fits_the_read_budget() {
        let (_dir, mut r) = project();
        let docs: Vec<Value> = (0..300)
            .map(|i| json!({"op": "create", "type": "doc",
                "fields": {"name": format!("doc-{i}"), "title": format!("A document title number {i}"), "doc_type": "page"}}))
            .collect();
        write(&mut r, "work", Value::Array(docs)).unwrap();
        land(&mut r, "work").unwrap();
        let mut st = McpState::new(Arc::new(Local::new(r)));
        let s = rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-3", "role": "reader"})),
        )
        .unwrap();
        assert!(
            tokens(&s["overview"]) <= DEFAULT,
            "{} tokens",
            tokens(&s["overview"])
        );
        assert_eq!(
            s["overview"]["truncated"], true,
            "300 docs do not fit: {}",
            s["overview"]
        );
    }

    /// A build warning the session's own reply is about to carry is reserved in its overview, as
    /// `rdy_overview` reserves a taken one: the connection binds only as the session ends.
    #[test]
    fn sesov1_the_build_warning_a_session_owes_is_reserved_in_its_overview() {
        let (_dir, mut r) = project();
        let docs: Vec<Value> = (0..300)
            .map(|i| json!({"op": "create", "type": "doc",
                "fields": {"name": format!("doc-{i}"), "title": format!("A document title number {i}"), "doc_type": "page"}}))
            .collect();
        write(&mut r, "work", Value::Array(docs)).unwrap();
        land(&mut r, "work").unwrap();
        let mut st = McpState::new(Arc::new(Local::new(r)));
        let plain = rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-4", "role": "reader"})),
        )
        .unwrap();
        let warning = DaemonBuildWarning {
            version: "1.0.0".into(),
            daemon_build: "aaaaaaaa".into(),
            client_build: "bbbbbbbb".into(),
        };
        let owed = warning.tokens();
        st.build_warning = Some(warning);
        let held = rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-5", "role": "reader"})),
        )
        .unwrap();
        assert!(
            tokens(&held["overview"]) + owed <= DEFAULT,
            "{} tokens and {owed} for the warning",
            tokens(&held["overview"])
        );
        assert!(tokens(&held["overview"]) < tokens(&plain["overview"]));
        // a warning already told to this actor and run is not owed again
        st.hub
            .claims()
            .take_build_warning(&("agent:ov".into(), Some("ov-6".into())));
        let told = rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-6", "role": "reader"})),
        )
        .unwrap();
        assert_eq!(tokens(&told["overview"]), tokens(&plain["overview"]));
    }

    /// A project that carries a removal it does not repeat, with `extra` more targets in the
    /// source's request: its warning is whole and outside the fit, so a big one leaves the
    /// 1,000-token overview no room.
    fn carrying(extra: usize) -> tempfile::TempDir {
        let (dir, mut r) = project();
        write(
            &mut r,
            "work",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Launch", "doc_type": "page"}},
                {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "The launch code is ZEBRA-7731."}
            ]),
        )
        .unwrap();
        land(&mut r, "work").unwrap();
        r.close().unwrap();
        crate::mcp_carried_warning::carry_with(dir.path(), extra);
        dir
    }

    #[test]
    fn sesov1_an_overview_that_cannot_be_read_does_not_undo_the_session() {
        // the warning of one target fits; the warning of sixty cannot, at the default budget
        let small = carrying(0);
        let mut st = McpState::new(Arc::new(Local::open(small.path()).unwrap()));
        let s = rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-s", "role": "reader"})),
        )
        .unwrap();
        assert!(s["overview"]["redaction_warnings"].is_array(), "{s}");
        let big = carrying(60);
        let mut st = McpState::new(Arc::new(Local::open(big.path()).unwrap()));
        let held = rdy_overview(&mut st, p(json!({"max_tokens": 4000})));
        assert!(held.is_err(), "no session yet");
        let s = rdy_session(
            &mut st,
            p(json!({"actor": "agent:ov", "run": "ov-s", "role": "reader", "areas": []})),
        )
        .unwrap_or_else(|e| panic!("the overview undid the session: {e:?}"));
        assert_eq!(s["overview"], Value::Null, "{s}");
        let why = s["overview_error"]
            .as_str()
            .unwrap_or_else(|| panic!("{s}"));
        assert!(why.starts_with("E_REDACTION_BUDGET: "), "{why}");
        assert_eq!(
            (s["view"].as_str(), s["role"].as_str()),
            (Some("ov-s"), Some("reader"))
        );
        assert!(s["pending"].is_object() && s["propose"].is_object(), "{s}");
        // the session is set, with the view and the role of the call, and a read that names a
        // budget the warning fits in answers whole
        assert_eq!(st.view, "ov-s");
        assert_eq!(
            st.session.as_ref().map(|s| s.actor.as_str()),
            Some("agent:ov")
        );
        let again = rdy_overview(&mut st, p(json!({}))).unwrap_err();
        assert_eq!(again.code, "E_REDACTION_BUDGET");
        let whole = rdy_overview(&mut st, p(json!({"max_tokens": 4000}))).unwrap();
        assert_eq!(whole["session"]["view"], "ov-s", "{whole}");
        assert_eq!(
            whole["redaction_warnings"][0]["issues"]
                .as_array()
                .map(Vec::len),
            Some(61)
        );
    }

    #[test]
    fn sesov1_a_refused_claim_leaves_the_prior_session_as_it_was() {
        let mut n = nested();
        let before = (
            n.st.view.clone(),
            n.st.session.as_ref().map(|s| s.actor.clone()),
        );
        let hub = Arc::clone(&n.st.hub);
        n.st.bound = Some(("agent:ov".into(), Some("ov-1".into())));
        for args in [
            // another actor and run than the connection's
            json!({"actor": "agent:other", "run": "ov-9", "role": "writer"}),
            // a role that is none
            json!({"actor": "agent:ov", "run": "ov-1", "role": "boss"}),
            // a view a writer cannot hold
            json!({"actor": "agent:ov", "run": "ov-1", "role": "writer", "view": "canon"}),
            // an area the pack does not have
            json!({"actor": "agent:ov", "run": "ov-1", "role": "writer", "areas": ["nope"]}),
        ] {
            let e = rdy_session(&mut n.st, p(args.clone())).unwrap_err();
            assert!(!e.code.is_empty(), "{args}");
            assert_eq!(
                (
                    n.st.view.clone(),
                    n.st.session.as_ref().map(|s| s.actor.clone())
                ),
                before,
                "{args}: the prior session was touched"
            );
        }
        assert!(
            hub.claims()
                .get(&("agent:other".to_string(), Some("ov-9".to_string())))
                .is_none()
        );
        // and the session that stood still answers
        assert!(overview(&mut n, json!({})).is_ok());
    }
}

/// `rdy_context` takes `ids` or `path` as well as `id` (D-S033V).
mod context_sets {
    use super::*;
    use rdy_engine::RdyError;
    use rdy_engine::engine::Local;
    use rdy_mcp::tools::{McpState, rdy_context, rdy_session};
    use rdy_qa::fixtures::{project, write};
    use std::sync::Arc;

    const SECRET: &str = "Hidden body that only the other view holds.";

    fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
        serde_json::from_value(v).unwrap()
    }

    struct Set {
        _dir: tempfile::TempDir,
        st: McpState,
        doc: String,
        /// The three terms, in tree order.
        terms: Vec<String>,
        /// A block only another view holds.
        secret: String,
    }

    /// Doc `top` (key `top`) holds a section and three terms, with a long claim list below them;
    /// all landed. Another view, `other`, holds one more block. The session writes in `mine`.
    fn set() -> Set {
        let (dir, mut r) = project();
        let mut ops = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "top", "title": "Top", "doc_type": "page"}}),
            json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}}),
            json!({"op": "create", "type": "term", "id": "$t0", "parent": "$s", "fields": {"name": "Alpha"}, "body": "First term."}),
            json!({"op": "create", "type": "term", "id": "$t1", "parent": "$s", "fields": {"name": "Beta"}, "body": "Second term."}),
            json!({"op": "create", "type": "term", "id": "$t2", "parent": "$s", "fields": {"name": "Gamma"}, "body": "Third term."}),
        ];
        for i in 0..60 {
            ops.push(json!({"op": "create", "type": "claim", "id": format!("$c{i}"), "parent": "$s",
                "body": format!("Claim {i} is a sentence that runs long enough to cost real tokens in a read.")}));
        }
        let w = write(&mut r, "seed", Value::Array(ops)).unwrap();
        let doc = w.created["$d"].to_string();
        let section = w.created["$s"].to_string();
        let terms = (0..3)
            .map(|i| w.created[&format!("$t{i}")].to_string())
            .collect();
        land(&mut r, "seed").unwrap();
        let o = write(
            &mut r,
            "other",
            json!([{"op": "create", "type": "claim", "id": "$x", "parent": section, "body": SECRET}]),
        )
        .unwrap();
        let secret = o.created["$x"].to_string();
        write(
            &mut r,
            "mine",
            json!([{"op": "create", "type": "claim", "parent": section, "body": "Mine."}]),
        )
        .unwrap();
        let mut st = McpState::new(Arc::new(Local::new(r)));
        rdy_session(
            &mut st,
            p(json!({"actor": "agent:ctx", "run": "ctx-1", "role": "writer", "view": "mine"})),
        )
        .unwrap();
        Set {
            _dir: dir,
            st,
            doc,
            terms,
            secret,
        }
    }

    fn ctx(s: &mut Set, args: Value) -> Result<Value, RdyError> {
        rdy_context(&mut s.st, p(args))
    }

    fn ids_of(v: &Value) -> Vec<String> {
        v["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn ctxs1_a_single_id_keeps_its_shape() {
        let mut s = set();
        let a = json!({"id": s.terms[0]});
        let v = ctx(&mut s, a).unwrap();
        assert_eq!(v["id"], json!(s.terms[0]));
        assert!(v.get("blocks").is_none());
        assert!(v["history"].is_array());
    }

    #[test]
    fn ctxs1_exactly_one_selector_is_named() {
        let mut s = set();
        let t = s.terms[0].clone();
        for args in [
            json!({}),
            json!({"id": t, "ids": [t]}),
            json!({"id": t, "path": "top"}),
            json!({"ids": [t], "path": "top"}),
            json!({"id": t, "ids": [t], "path": "top"}),
        ] {
            let e = ctx(&mut s, args.clone()).unwrap_err();
            assert_eq!(e.code, "E_BAD_INPUT", "{args}");
        }
    }

    #[test]
    fn ctxs1_empty_ids_and_empty_entries_are_refused() {
        let mut s = set();
        let t = s.terms[0].clone();
        for args in [
            json!({"ids": []}),
            json!({"ids": [t, ""]}),
            json!({"ids": ["  "]}),
            json!({"path": ""}),
        ] {
            let e = ctx(&mut s, args.clone()).unwrap_err();
            assert_eq!(e.code, "E_BAD_INPUT", "{args}");
        }
    }

    #[test]
    fn ctxs1_ids_repeat_once_in_first_occurrence_order() {
        let mut s = set();
        let (a, b, c) = (s.terms[0].clone(), s.terms[1].clone(), s.terms[2].clone());
        let v = ctx(
            &mut s,
            json!({"ids": [c, a, c, b, a, "top"], "max_tokens": 20000}),
        )
        .unwrap();
        let got = ids_of(&v);
        assert_eq!(got[..3], [c.clone(), a.clone(), b.clone()][..]);
        // the doc is named by its key: one more block, last
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got[3], s.doc);
        assert!(v.get("truncated").is_none());
        // the same block by id and by key is one block
        let a = json!({"ids": [s.doc, "top"]});
        let v = ctx(&mut s, a).unwrap();
        assert_eq!(ids_of(&v).len(), 1);
    }

    #[test]
    fn ctxs1_an_absent_id_is_its_own_error_and_costs_the_rest_nothing() {
        let mut s = set();
        let (a, b) = (s.terms[0].clone(), s.terms[1].clone());
        let v = ctx(
            &mut s,
            json!({"ids": [a, "t-ZZZZZ", b], "max_tokens": 20000}),
        )
        .unwrap();
        let blocks = v["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0]["id"], json!(a));
        assert!(blocks[0].get("error").is_none());
        assert_eq!(blocks[1]["id"], json!("t-ZZZZZ"));
        assert_eq!(blocks[1]["error"]["code"], json!("E_UNKNOWN_BLOCK"));
        assert_eq!(blocks[2]["id"], json!(b));
    }

    #[test]
    fn ctxs1_a_block_of_another_view_is_absent_and_its_body_is_not_said() {
        let mut s = set();
        let a = s.terms[0].clone();
        let args = json!({"ids": [s.secret, a], "max_tokens": 20000});
        let v = ctx(&mut s, args).unwrap();
        let blocks = v["blocks"].as_array().unwrap();
        assert_eq!(blocks[0]["error"]["code"], json!("E_UNKNOWN_BLOCK"));
        assert_eq!(blocks[1]["id"], json!(a));
        let text = v.to_string();
        assert!(!text.contains(SECRET), "{text}");
        assert!(!text.contains("other"), "{text}");
        // a path never reaches into it either
        let v = ctx(&mut s, json!({"path": "top", "max_tokens": 100000})).unwrap();
        assert!(!v.to_string().contains(SECRET));
        // and an explicit foreign scope that does not exist is refused whole
        assert!(ctx(&mut s, json!({"ids": [a], "scope": "view:nobody"})).is_err());
    }

    #[test]
    fn ctxs1_a_path_reads_its_blocks_in_tree_order() {
        let mut s = set();
        let v = ctx(&mut s, json!({"path": "top", "max_tokens": 100000})).unwrap();
        let got = ids_of(&v);
        // doc, section, then the terms and claims in the order they were written
        assert_eq!(got[0], s.doc);
        assert_eq!(got[2..5], s.terms[..]);
        // 1 doc, 1 section, 3 terms, 60 claims, and the session's own claim
        assert_eq!(got.len(), 66);
        assert!(v.get("truncated").is_none());
        assert!(ctx(&mut s, json!({"path": "no-such-doc"})).is_err());
    }

    #[test]
    fn ctxs1_a_set_is_one_scope_and_the_scope_applies_to_every_block() {
        let mut s = set();
        let args = json!({"ids": [s.secret], "scope": "view:other", "max_tokens": 5000});
        let v = ctx(&mut s, args).unwrap();
        assert_eq!(v["blocks"][0]["id"], json!(s.secret));
        assert!(v["blocks"][0].get("error").is_none());
        let v = ctx(
            &mut s,
            json!({"path": "top", "scope": "canon", "max_tokens": 100000}),
        )
        .unwrap();
        assert_eq!(ids_of(&v).len(), 65);
    }

    #[test]
    fn ctxs1_the_reply_fits_the_budget_and_says_what_it_cut() {
        let mut s = set();
        for max in [None, Some(300), Some(2000)] {
            let mut args = json!({"path": "top"});
            if let Some(m) = max {
                args["max_tokens"] = json!(m);
            }
            let v = ctx(&mut s, args).unwrap();
            let limit = max.unwrap_or(1000);
            assert!(
                v.to_string().len() / 4 <= limit,
                "{max:?}: {}",
                v.to_string().len() / 4
            );
            assert_eq!(v["truncated"], json!(true), "{max:?}");
            let kept = v["blocks"].as_array().unwrap().len();
            assert!(kept >= 1);
            assert_eq!(v["omitted"], json!(66 - kept));
            // the first cut block is what to read next
            assert_eq!(
                v["omitted_ids"].as_array().unwrap().len(),
                20.min(66 - kept)
            );
        }
        // continuing at the omitted ids reads the rest in order, without a gap
        let first = ctx(&mut s, json!({"path": "top", "max_tokens": 1000})).unwrap();
        let next: Vec<Value> = first["omitted_ids"].as_array().unwrap().clone();
        let more = ctx(&mut s, json!({"ids": next, "max_tokens": 100000})).unwrap();
        assert_eq!(
            ids_of(&more),
            next.iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn ctxs1_oversized_input_is_refused() {
        let mut s = set();
        let many: Vec<String> = (0..101).map(|i| format!("t-{i:05}")).collect();
        let e = ctx(&mut s, json!({"ids": many})).unwrap_err();
        assert_eq!(e.code, "E_LIMIT");
        let a = json!({"ids": [s.terms[0]], "max_tokens": 100_001});
        let e = ctx(&mut s, a).unwrap_err();
        assert_eq!(e.code, "E_LIMIT");
        // a single huge id text is one local error, not a failure
        let long = "x".repeat(100_000);
        let v = ctx(&mut s, json!({"ids": [long], "max_tokens": 1000})).unwrap();
        assert!(v.to_string().len() / 4 <= 1000);
        assert!(v["blocks"][0].get("error").is_some());
    }

    #[test]
    fn ctxs1_a_pinned_or_cited_id_in_a_set_is_its_own_error() {
        let mut s = set();
        let a = s.terms[0].clone();
        let v = ctx(
            &mut s,
            json!({"ids": [format!("{a}@abcdef012345"), "other-repo:t-ZZZZZ"], "max_tokens": 5000}),
        )
        .unwrap();
        for b in v["blocks"].as_array().unwrap() {
            assert_eq!(b["error"]["code"], json!("E_BAD_INPUT"), "{b}");
        }
    }
}

/// cost5: a write result lists the version its committed change gave each surviving block it
/// touched (D-S033V), read from that change and never from a later head. The tools run in this
/// process on a `Local` engine; a version is checked against `rdy_context`, which reads the
/// view, and against `rdy_context` of `id@version`, which reads that version whatever has
/// been written since.
mod write_versions {
    use super::*;
    use rdy_engine::RdyError;
    use rdy_engine::engine::Local;
    use rdy_mcp::entity_tools::rdy_accept;
    use rdy_mcp::tools::{
        McpState, rdy_context, rdy_decide, rdy_revoke, rdy_session, rdy_supersede, rdy_write,
    };
    use rdy_qa::fixtures::project;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
        serde_json::from_value(v).unwrap()
    }

    struct World {
        _dir: tempfile::TempDir,
        engine: Arc<Local>,
        st: McpState,
    }

    fn session(engine: &Arc<Local>) -> McpState {
        let mut st = McpState::new(engine.clone());
        rdy_session(
            &mut st,
            p(json!({"actor": "agent:wv", "run": "wv-1", "role": "writer"})),
        )
        .unwrap();
        st
    }

    fn world() -> World {
        let (dir, r) = project();
        let engine = Arc::new(Local::new(r));
        let st = session(&engine);
        World {
            _dir: dir,
            engine,
            st,
        }
    }

    fn write(st: &mut McpState, ops: Value) -> Value {
        rdy_write(st, p(json!({"ops": ops}))).unwrap()
    }

    fn live(st: &mut McpState, id: &str) -> Value {
        rdy_context(st, p(json!({"id": id}))).unwrap()["version"].clone()
    }

    /// The version that `change` wrote to `id`, as the block's history names it: a readback
    /// scoped to that one change, whatever was written to the block after it.
    fn written_by(st: &mut McpState, id: &str, change: &Value) -> Value {
        let c = rdy_context(st, p(json!({"id": id}))).unwrap();
        let rows: Vec<&Value> = c["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| h["change"] == *change)
            .collect();
        assert_eq!(rows.len(), 1, "{id} has one version from {change}: {c}");
        rows[0]["version"].clone()
    }

    /// Every block `v` lists has, as its version, what its own change wrote.
    fn assert_committed(st: &mut McpState, v: &Value) {
        for (i, ver) in v["versions"].as_object().unwrap() {
            assert_eq!(*ver, written_by(st, i, &v["change"]), "{i}: {v}");
        }
    }

    fn keys(v: &Value) -> BTreeSet<String> {
        v["versions"]
            .as_object()
            .unwrap_or_else(|| panic!("no versions object: {v}"))
            .keys()
            .cloned()
            .collect()
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn id(v: &Value, name: &str) -> String {
        v["created"][name].as_str().unwrap().to_string()
    }

    /// A doc, a section and claims `$c0..` under it.
    fn doc(st: &mut McpState, claims: usize) -> Value {
        let mut ops = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "w", "title": "W", "doc_type": "page"}}),
            json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "S"}}),
        ];
        for i in 0..claims {
            ops.push(json!({"op": "create", "type": "claim", "id": format!("$c{i}"), "parent": "$s", "body": format!("Claim {i}.")}));
        }
        write(st, Value::Array(ops))
    }

    #[test]
    fn wver1_a_create_lists_every_created_block_at_its_read_version() {
        let mut w = world();
        let v = doc(&mut w.st, 2);
        let created: BTreeSet<String> = v["created"]
            .as_object()
            .unwrap()
            .values()
            .map(|x| x.as_str().unwrap().to_string())
            .collect();
        assert_eq!(keys(&v), created, "{v}");
        for (i, ver) in v["versions"].as_object().unwrap() {
            assert_eq!(*ver, live(&mut w.st, i), "{i}");
        }
        assert_committed(&mut w.st, &v);
    }

    #[test]
    fn wver1_a_listed_version_is_the_next_base_and_a_stale_one_is_refused() {
        let mut w = world();
        let v = doc(&mut w.st, 1);
        let c = id(&v, "$c0");
        let first = v["versions"][&c].clone();
        let u = write(
            &mut w.st,
            json!([{"op": "update", "id": c, "base": first, "body": "Two."}]),
        );
        let second = u["versions"][&c].clone();
        assert_ne!(first, second);
        let e = rdy_write(
            &mut w.st,
            p(json!({"ops": [{"op": "update", "id": c, "base": first, "body": "Three."}]})),
        )
        .unwrap_err();
        assert_eq!(e.code, "E_STALE_BASE");
        // the refusal wrote nothing and says nothing of versions
        assert_eq!(live(&mut w.st, &c), second);
        assert!(!serde_json::to_string(&e).unwrap().contains("versions"));
        write(
            &mut w.st,
            json!([{"op": "update", "id": c, "base": second, "body": "Three."}]),
        );
    }

    #[test]
    fn wver1_an_update_that_moves_the_block_lists_it_once() {
        let mut w = world();
        let v = doc(&mut w.st, 2);
        let (s, a, b) = (id(&v, "$s"), id(&v, "$c0"), id(&v, "$c1"));
        let u = write(
            &mut w.st,
            json!([{"op": "update", "id": a, "body": "A2.", "move_to": {"parent": s, "after": b}}]),
        );
        assert_eq!(keys(&u), set(&[&a]), "{u}");
        assert_eq!(u["versions"][&a], live(&mut w.st, &a));
    }

    #[test]
    fn wver1_a_block_changed_twice_in_one_write_is_refused_and_lists_nothing() {
        let mut w = world();
        let v = doc(&mut w.st, 1);
        let (s, c) = (id(&v, "$s"), id(&v, "$c0"));
        let before = live(&mut w.st, &c);
        for ops in [
            json!([
                {"op": "update", "id": c, "body": "One."},
                {"op": "update", "id": c, "body": "Two."}
            ]),
            json!([
                {"op": "update", "id": c, "body": "One."},
                {"op": "move", "id": c, "parent": s}
            ]),
            json!([
                {"op": "create", "type": "claim", "id": "$n", "parent": s, "body": "New."},
                {"op": "update", "id": "$n", "body": "Newer."}
            ]),
        ] {
            let e = rdy_write(&mut w.st, p(json!({"ops": ops}))).unwrap_err();
            assert_eq!(e.code, "E_BAD_INPUT", "{e:?}");
            assert!(!serde_json::to_string(&e).unwrap().contains("versions"));
        }
        assert_eq!(live(&mut w.st, &c), before, "a refusal writes nothing");
    }

    #[test]
    fn wver1_a_delete_is_absent_a_move_is_listed_and_a_mixed_batch_lists_the_survivors() {
        let mut w = world();
        let v = doc(&mut w.st, 4);
        let (s, a, b, c, d) = (
            id(&v, "$s"),
            id(&v, "$c0"),
            id(&v, "$c1"),
            id(&v, "$c2"),
            id(&v, "$c3"),
        );
        let del = write(&mut w.st, json!([{"op": "delete", "id": a}]));
        assert_eq!(
            del["versions"],
            json!({}),
            "a write that only deletes has no version to list: {del}"
        );
        let m = write(
            &mut w.st,
            json!([{"op": "move", "id": c, "parent": s, "before": b}]),
        );
        assert_eq!(keys(&m), set(&[&c]), "{m}");
        assert_eq!(m["versions"][&c], live(&mut w.st, &c));
        // create, update, move and delete in one write: the deleted block has no entry
        let x = write(
            &mut w.st,
            json!([
                {"op": "create", "type": "claim", "id": "$n", "parent": s, "body": "New."},
                {"op": "update", "id": d, "body": "D2."},
                {"op": "move", "id": c, "parent": s, "after": d},
                {"op": "delete", "id": b}
            ]),
        );
        let n = id(&x, "$n");
        assert_eq!(keys(&x), set(&[&n, &c, &d]), "{x}");
        for i in [&n, &c, &d] {
            assert_eq!(x["versions"][i], live(&mut w.st, i), "{i}");
        }
        assert_committed(&mut w.st, &x);
        assert!(x["versions"].get(&b).is_none());
        assert!(rdy_context(&mut w.st, p(json!({"id": b}))).is_err());
    }

    #[test]
    fn wver1_a_rebalance_lists_the_siblings_it_re_keys() {
        let mut w = world();
        let v = doc(&mut w.st, 1);
        let s = id(&v, "$s");
        // inserting before the first child again and again lengthens the order keys
        let mut first = id(&v, "$c0");
        for i in 0..40 {
            let n = write(
                &mut w.st,
                json!([{"op": "create", "type": "claim", "id": "$n", "parent": s, "before": first, "body": format!("N{i}.")}]),
            );
            first = id(&n, "$n");
        }
        let r = write(&mut w.st, json!([{"op": "rebalance", "parent": s}]));
        let listed = keys(&r);
        assert!(listed.len() > 1, "{r}");
        for i in &listed {
            assert_eq!(r["versions"][i], live(&mut w.st, i), "{i}");
        }
        assert_committed(&mut w.st, &r);
    }

    #[test]
    fn wver1_a_doc_move_lists_the_blocks_whose_keys_followed_it() {
        let mut w = world();
        let v = write(
            &mut w.st,
            json!([
                {"op": "create", "type": "folder", "id": "$f", "fields": {"name": "area", "title": "Area"}},
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "w", "title": "W", "doc_type": "page"}}
            ]),
        );
        let (f, d) = (id(&v, "$f"), id(&v, "$d"));
        let m = write(&mut w.st, json!([{"op": "move", "id": d, "parent": f}]));
        let listed = keys(&m);
        assert!(listed.contains(&d), "{m}");
        for i in &listed {
            assert_eq!(m["versions"][i], live(&mut w.st, i), "{i}");
        }
        assert_committed(&mut w.st, &m);
    }

    #[test]
    fn wver1_decide_supersede_and_revoke_list_the_decision_they_create() {
        let mut w = world();
        let one = |w: &mut World, v: Value| {
            let new = id(&v, "$decision");
            assert_eq!(keys(&v), set(&[&new]), "{v}");
            assert_eq!(v["versions"][&new], live(&mut w.st, &new), "{v}");
            assert_committed(&mut w.st, &v);
            new
        };
        let d = rdy_decide(&mut w.st, p(json!({"statement": "Use one ledger."}))).unwrap();
        let first = one(&mut w, d);
        let s = rdy_supersede(
            &mut w.st,
            p(json!({"old": first, "decision": {"statement": "Use two ledgers."}})),
        )
        .unwrap();
        let second = one(&mut w, s);
        let r = rdy_revoke(
            &mut w.st,
            p(json!({"target": second, "reason": "no ledger at all"})),
        )
        .unwrap();
        one(&mut w, r);
    }

    #[test]
    fn wver1_accept_lists_the_blocks_it_links() {
        let mut w = world();
        let v = write(
            &mut w.st,
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "ops", "title": "Ops", "doc_type": "overview"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Summary"}},
                {"op": "create", "type": "entity", "id": "$e", "parent": "$s", "fields": {"name": "Ledger service", "aliases": ["ledger"]}}
            ]),
        );
        let s = id(&v, "$s");
        let c = write(
            &mut w.st,
            json!([{"op": "create", "type": "claim", "id": "$c", "parent": s, "body": "The ledger is append-only."}]),
        );
        let claim = id(&c, "$c");
        let a = rdy_accept(&mut w.st, p(json!({"suggestions": c["suggestions"]}))).unwrap();
        assert_eq!(keys(&a), set(&[&claim]), "{a}");
        assert_eq!(a["versions"][&claim], live(&mut w.st, &claim), "{a}");
        assert_committed(&mut w.st, &a);
        assert_ne!(a["versions"][&claim], c["versions"][&claim]);
    }

    /// The first write's result is its own commit's, whatever a second session writes to the
    /// block before the result is read: its version names the first write's block under a
    /// scoped readback of `id@version`, and is no longer the view's.
    #[test]
    fn wver1_a_competing_later_write_changes_nothing_in_an_earlier_result() {
        let mut w = world();
        let v = doc(&mut w.st, 1);
        let c = id(&v, "$c0");
        let mut other = session(&w.engine);
        let mine = write(
            &mut w.st,
            json!([{"op": "update", "id": c, "body": "Mine."}]),
        );
        let theirs = write(
            &mut other,
            json!([{"op": "update", "id": c, "body": "Theirs."}]),
        );
        let (mine_v, theirs_v) = (mine["versions"][&c].clone(), theirs["versions"][&c].clone());
        assert_ne!(mine_v, theirs_v);
        let head = rdy_context(&mut w.st, p(json!({"id": c}))).unwrap();
        assert_eq!(head["version"], theirs_v);
        assert_eq!(head["body"], "Theirs.");
        // the readback scoped to each write's own change finds that write's version, and the
        // first result still names it though the view has moved on
        assert_eq!(written_by(&mut w.st, &c, &mine["change"]), mine_v);
        assert_eq!(written_by(&mut w.st, &c, &theirs["change"]), theirs_v);
        assert_ne!(live(&mut w.st, &c), mine_v);
    }

    /// A write the engine refuses names no version and leaves the block as it was.
    #[test]
    fn wver1_a_refused_write_has_no_versions_and_writes_nothing() {
        let mut w = world();
        let v = doc(&mut w.st, 1);
        let c = id(&v, "$c0");
        let before = live(&mut w.st, &c);
        let e: RdyError = rdy_write(
            &mut w.st,
            p(json!({"ops": [
                {"op": "update", "id": c, "body": "Never."},
                {"op": "update", "id": "c-ZZZZZ", "body": "No such block."}
            ]})),
        )
        .unwrap_err();
        assert!(!e.code.is_empty());
        assert_eq!(live(&mut w.st, &c), before);
    }
}

/// D-S033V: a warning is shown once per block, code and session. The words of a warning are not
/// part of its identity; the repeats a reply leaves out are counted in `warnings_repeated`.
mod warn_once {
    use super::*;
    use rdy_engine::engine::Local;
    use rdy_mcp::tools::{McpState, rdy_session, rdy_write};
    use rdy_qa::fixtures::project;
    use std::sync::Arc;

    fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
        serde_json::from_value(v).unwrap()
    }

    fn open(engine: &Arc<Local>, actor: &str, run: &str) -> McpState {
        let mut st = McpState::new(engine.clone());
        rdy_session(
            &mut st,
            p(json!({"actor": actor, "run": run, "role": "writer"})),
        )
        .unwrap();
        st
    }

    fn write(st: &mut McpState, ops: Value) -> Value {
        rdy_write(st, p(json!({"ops": ops}))).unwrap()
    }

    /// The skeleton warnings of a reply, as (block, message).
    fn skeleton(v: &Value) -> Vec<(String, String)> {
        v["warnings"]
            .as_array()
            .unwrap_or_else(|| panic!("no warnings array: {v}"))
            .iter()
            .filter(|w| w["code"] == "W_SKELETON_MISSING")
            .map(|w| {
                (
                    w["block"].as_str().unwrap().to_string(),
                    w["message"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn repeated(v: &Value) -> u64 {
        v.get("warnings_repeated")
            .map_or(0, |n| n.as_u64().unwrap())
    }

    /// A doc of a type with required sections that it lacks, and one section.
    fn doc(st: &mut McpState, name: &str, doc_type: &str) -> Value {
        write(
            st,
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": name, "title": name, "doc_type": doc_type}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Notes"}}
            ]),
        )
    }

    fn claim(st: &mut McpState, parent: &str, body: &str) -> Value {
        write(
            st,
            json!([{"op": "create", "type": "claim", "parent": parent, "body": body}]),
        )
    }

    fn id(v: &Value, name: &str) -> String {
        v["created"][name].as_str().unwrap().to_string()
    }

    struct World {
        _dir: tempfile::TempDir,
        engine: Arc<Local>,
    }

    fn world() -> World {
        let (dir, r) = project();
        World {
            _dir: dir,
            engine: Arc::new(Local::new(r)),
        }
    }

    #[test]
    fn wonce1_one_call_and_its_repeats_in_one_session() {
        let w = world();
        let mut st = open(&w.engine, "agent:wo", "wo-1");
        let first = doc(&mut st, "plan", "overview");
        let (d, s) = (id(&first, "$d"), id(&first, "$s"));
        let told = skeleton(&first);
        assert!(told.len() >= 2, "{first}");
        assert!(told.iter().all(|(b, _)| *b == d), "{first}");
        assert_eq!(repeated(&first), 0, "{first}");
        // the next calls touch the same doc: nothing of it is told again, and the count says so
        for n in 0..3 {
            let again = claim(&mut st, &s, &format!("Claim {n}."));
            assert!(skeleton(&again).is_empty(), "{again}");
            assert_eq!(repeated(&again) as usize, told.len(), "{again}");
            assert!(again["warnings"].is_array(), "the key stays: {again}");
        }
    }

    #[test]
    fn wonce1_a_new_message_of_the_same_block_and_code_is_a_repeat() {
        let w = world();
        let mut st = open(&w.engine, "agent:wo", "wo-2");
        let first = doc(&mut st, "plan", "overview");
        let d = id(&first, "$d");
        // the doc's type changes: its missing sections, and so the words, are another's
        let moved = write(
            &mut st,
            json!([{"op": "update", "id": d, "fields": {"doc_type": "constraints"}}]),
        );
        assert!(skeleton(&moved).is_empty(), "{moved}");
        assert!(repeated(&moved) >= 1, "{moved}");
    }

    #[test]
    fn wonce1_another_block_of_the_same_code_is_told() {
        let w = world();
        let mut st = open(&w.engine, "agent:wo", "wo-3");
        let one = doc(&mut st, "plan-one", "overview");
        let two = doc(&mut st, "plan-two", "overview");
        assert_eq!(skeleton(&one).len(), skeleton(&two).len(), "{one} {two}");
        assert!(!skeleton(&two).is_empty(), "{two}");
        assert_ne!(skeleton(&one)[0].0, skeleton(&two)[0].0);
        assert_eq!(repeated(&two), 0, "{two}");
    }

    #[test]
    fn wonce1_a_new_session_hears_the_warnings_again() {
        let w = world();
        let mut st = open(&w.engine, "agent:wo", "wo-4");
        let first = doc(&mut st, "plan", "overview");
        let s = id(&first, "$s");
        assert!(skeleton(&claim(&mut st, &s, "One.")).is_empty());
        rdy_session(
            &mut st,
            p(json!({"actor": "agent:wo", "run": "wo-4", "role": "writer"})),
        )
        .unwrap();
        let fresh = claim(&mut st, &s, "Two.");
        assert_eq!(skeleton(&fresh).len(), skeleton(&first).len(), "{fresh}");
        assert_eq!(repeated(&fresh), 0, "{fresh}");
        assert!(skeleton(&claim(&mut st, &s, "Three.")).is_empty());
    }

    /// A reconnect is a new connection: its state has no memory of the old one's session, and
    /// the old one's repeats stay counted as they were.
    #[test]
    fn wonce1_a_reconnect_hears_the_warnings_again() {
        let w = world();
        let mut before = open(&w.engine, "agent:wo", "wo-5");
        let first = doc(&mut before, "plan", "overview");
        let s = id(&first, "$s");
        assert!(skeleton(&claim(&mut before, &s, "One.")).is_empty());
        let mut after = open(&w.engine, "agent:wo", "wo-5");
        let again = claim(&mut after, &s, "Two.");
        assert_eq!(skeleton(&again).len(), skeleton(&first).len(), "{again}");
        assert!(skeleton(&claim(&mut after, &s, "Three.")).is_empty());
        assert!(skeleton(&claim(&mut before, &s, "Four.")).is_empty());
    }

    /// Two claims, each with a doc of its own (a view belongs to its claim): each is told its doc
    /// once, and the warnings the other has spent do not spend its own.
    #[test]
    fn wonce1_two_claims_each_hear_their_own_once() {
        let w = world();
        let mut a = open(&w.engine, "agent:wo-a", "wo-a1");
        let mut b = open(&w.engine, "agent:wo-b", "wo-b1");
        let first_a = doc(&mut a, "plan-a", "overview");
        let sa = id(&first_a, "$s");
        for n in 0..2 {
            assert!(skeleton(&claim(&mut a, &sa, &format!("A{n}."))).is_empty());
        }
        let first_b = doc(&mut b, "plan-b", "overview");
        let sb = id(&first_b, "$s");
        assert_eq!(
            skeleton(&first_b).len(),
            skeleton(&first_a).len(),
            "{first_b}"
        );
        assert_eq!(repeated(&first_b), 0, "{first_b}");
        for n in 0..2 {
            assert!(skeleton(&claim(&mut b, &sb, &format!("B{n}."))).is_empty());
            assert!(skeleton(&claim(&mut a, &sa, &format!("A{n}."))).is_empty());
        }
    }

    /// Claims that write at once, each to a doc of its own: each is told its warnings exactly
    /// once, in its first call.
    #[test]
    fn wonce1_parallel_claims_are_each_told_once() {
        let w = world();
        let told: Vec<(usize, usize, usize)> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..4)
                .map(|i| {
                    let engine = w.engine.clone();
                    scope.spawn(move || {
                        let mut st = open(&engine, &format!("agent:wo-p{i}"), &format!("wo-p{i}"));
                        let first = doc(&mut st, &format!("plan-{i}"), "overview");
                        let s = id(&first, "$s");
                        let (one, two) = (
                            claim(&mut st, &s, &format!("P{i} 1.")),
                            claim(&mut st, &s, &format!("P{i} 2.")),
                        );
                        (
                            skeleton(&first).len(),
                            skeleton(&one).len(),
                            skeleton(&two).len(),
                        )
                    })
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        assert!(
            told.iter().all(|t| t.0 >= 2 && t.1 == 0 && t.2 == 0),
            "{told:?}"
        );
    }

    /// A refusal is not a warning: it comes as it is, every time, and spends no identity.
    #[test]
    fn wonce1_a_refusal_is_not_suppressed_and_spends_nothing() {
        let w = world();
        let mut st = open(&w.engine, "agent:wo", "wo-7");
        let bad = json!({"ops": [{"op": "update", "id": "c-ZZZZZ", "body": "No such block."}]});
        let codes: Vec<String> = (0..3)
            .map(|_| {
                rdy_write(&mut st, p(bad.clone()))
                    .unwrap_err()
                    .code
                    .to_string()
            })
            .collect();
        assert!(
            codes.iter().all(|c| *c == codes[0] && !c.is_empty()),
            "{codes:?}"
        );
        let first = doc(&mut st, "plan", "overview");
        assert!(!skeleton(&first).is_empty(), "{first}");
        for _ in 0..2 {
            assert_eq!(
                rdy_write(&mut st, p(bad.clone())).unwrap_err().code,
                codes[0]
            );
        }
    }
}
