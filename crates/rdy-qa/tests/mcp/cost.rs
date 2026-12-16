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
