//! r6202: compact tool discovery on the release binary (D-6XAC2, D-S033V, D-TXFHR). The full
//! `tools/list` result fits 48,000 bytes; every word the listing drops stays in full help
//! (`rdy_schema {tool}`, `rdy mcp --describe <tool>`) or in the tool's owning `rdy:` ruleset;
//! and every input the full schema accepted, an explicit null included, still works.
use rdy_qa::fixtures::{output_within, project, rdy_command};
use rdy_qa::mcp::McpClient;
use serde_json::{Value, json};
use std::time::Duration;

/// D-6XAC2: the most UTF-8 bytes the compact `tools/list` result may take.
const BUDGET: usize = 48_000;

/// The tools a release registers.
const TOOLS: usize = 65;

/// The descriptions of v0.60.0 and v0.61.0, captured from their signed release binaries.
const DESCRIPTIONS_0600: &str =
    include_str!("../../../rdy-mcp/tests/fixtures/tool-descriptions-0600.json");
const DESCRIPTIONS_0610: &str =
    include_str!("../../../rdy-mcp/tests/fixtures/tool-descriptions-0610.json");

/// The closed list of v0.60.0 sentences that 0.61.0 replaced, each with its replacement
/// sentences, which full help must hold instead. D-6XAC2 keeps sentences that leave the
/// listing; it does not undo a later release's rewording.
const REPLACED_IN_0610: [(&str, &str, &[&str]); 6] = [
    (
        "rdy_answer",
        "A defer card, a reaffirm card, and an approve card showing a concern or fail check verdict that no person accepted have no recommended option.",
        &[
            "Before all_recommended answers anything, it checks every listed ref.",
            "If one has no recommended option, the call refuses with E_BAD_INPUT and names every such ref.",
        ],
    ),
    (
        "rdy_answer",
        "all_recommended refuses them with E_BAD_INPUT (<ref> has no recommended option); answer each of them on its own.",
        &["Answer each of those items on its own."],
    ),
    (
        "rdy_export",
        "With a profile: canon, tag:<version> or landing:<id>.",
        &["A profile uses the selected scope too."],
    ),
    (
        "rdy_plan",
        "Which acts an item takes depends on its kind.",
        &["The item's kind and edge determine its acts."],
    ),
    (
        "rdy_plan",
        "true with a confirm group: also repin each matched item's subject to its cause, in one change before the answers.",
        &[
            "true with a confirm group: repin matched confirm subjects to their causes in one change before the answers.",
        ],
    ),
    (
        "rdy_propose",
        "Which acts an item takes depends on its kind.",
        &["The item's kind and edge determine its acts."],
    ),
];

/// The four rdy_query sentences replaced in M5c in both signed description fixtures.
/// Each replacement must appear in full help; no other tool's old copy is exempt.
const REPLACED_IN_M5C: [(&str, &str, &[&str]); 4] = [
    (
        "rdy_query",
        "Filter blocks with an expression, such as type = decision and status = live.",
        &[
            "Filter blocks with an expression, such as type = decision and status = live, or run a query: a filter, then stages after a lone |.",
        ],
    ),
    (
        "rdy_query",
        "Returns matches {id, block_type, path, summary} in reading order, and total.",
        &["filter returns matches {id, block_type, path, summary} in reading order, and total."],
    ),
    (
        "rdy_query",
        "max_tokens defaults to 4000; a cut result carries next: pass it as page with the same filter and scope.",
        &[
            "max_tokens defaults to 4000; a cut result carries next: pass it as page with the same request.",
        ],
    ),
    (
        "rdy_query",
        "next from the previous page, with the same filter and scope.",
        &["next from the previous page, with the same filter or query and scope."],
    ),
];

/// The sentences replaced when rdy_search and rdy_suspects took the 1000-token read default, in both signed
/// description fixtures. Each replacement must appear in full help.
const REPLACED_IN_READ_DEFAULT: [(&str, &str, &[&str]); 3] = [
    (
        "rdy_suspects",
        "max_tokens defaults to 4000; a cut result drops items from the end and carries next: pass it as page with the same scope until next is absent.",
        &[
            "max_tokens defaults to 1000; a cut result drops items from the end and carries next: pass it as page with the same scope until next is absent.",
        ],
    ),
    (
        "rdy_search",
        "The budget for this page of matches (default 4000).",
        &["The budget for this page of matches (default 1000)."],
    ),
    (
        "rdy_suspects",
        "The budget of the reply, at most 100000 (default 4000).",
        &["The budget of the reply, at most 100000 (default 1000)."],
    ),
];

/// A connection on a fresh project, bound to an agent session; the project directory lives as
/// long as the connection.
fn session() -> (tempfile::TempDir, McpClient) {
    let (dir, r) = project();
    drop(r);
    let mut c = McpClient::start(dir.path());
    c.call(
        "rdy_session",
        json!({"actor": "agent:r6202", "run": "r1", "role": "writer"}),
    )
    .ok();
    (dir, c)
}

/// `rdy_schema {tool}` over this connection: the MCP path of full help.
fn schema_help(c: &mut McpClient, tool: &str) -> Value {
    c.call("rdy_schema", json!({"tool": tool})).ok()
}

/// Every `description` string in a schema's keywords; data keywords are not searched.
fn notes(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                match (k.as_str(), x) {
                    ("description", Value::String(d)) => out.push(d.clone()),
                    ("enum" | "const" | "default" | "examples" | "required", _) => {}
                    ("properties" | "$defs", Value::Object(props)) => {
                        props.values().for_each(|s| notes(s, out))
                    }
                    _ => notes(x, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| notes(x, out)),
        _ => {}
    }
}

/// The sentences of `text`: split after `.`, `!` or `?` and the whitespace that follows.
fn sentences(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut start = 0;
    let bytes = text.as_bytes();
    for (i, c) in text.char_indices() {
        let end = i + c.len_utf8();
        if matches!(c, '.' | '!' | '?') && bytes.get(end).is_none_or(|b| b.is_ascii_whitespace()) {
            let s = text[start..end].trim();
            if !s.is_empty() {
                out.push(s.to_string());
            }
            start = end;
        }
    }
    let rest = text[start..].trim();
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

/// The full text a tool's help gives: its description and every note of its input schema.
fn help_text(help: &Value) -> String {
    let mut all = vec![help["description"].as_str().unwrap_or_default().to_string()];
    notes(&help["inputSchema"], &mut all);
    all.join("\n")
}

/// The text of `tool`'s owning `rdy:` ruleset, as this release ships it; empty for a tool no
/// ruleset owns.
fn ruleset_text(tool: &str) -> String {
    let Some(name) = rdy_engine::kungfu::policy(tool)
        .and_then(|p| p.ruleset)
        .and_then(|r| r.strip_prefix("rdy:"))
    else {
        return String::new();
    };
    rdy_engine::embedded_guide::RULESETS
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.rows.iter().map(|r| r.text).collect::<String>())
        .unwrap_or_default()
}

/// The fixture's `(tool, every description string)` pairs.
fn fixture(text: &str) -> Vec<(String, Vec<String>)> {
    let v: Value = serde_json::from_str(text).expect("the fixture is JSON");
    v["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| {
            let mut all = vec![t["description"].as_str().unwrap().to_string()];
            for p in t["parameters"].as_array().unwrap() {
                all.push(p["description"].as_str().unwrap().to_string());
            }
            (t["name"].as_str().unwrap().to_string(), all)
        })
        .collect()
}

#[test]
fn r6202_full_listing_fits_48000_bytes() {
    let (_dir, mut c) = session();
    let result = c.tools_result();
    let tools = result["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), TOOLS, "every registered tool is listed");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let table: Vec<&str> = rdy_engine::kungfu::TOOLS.iter().map(|p| p.tool).collect();
    assert_eq!(
        names, table,
        "the listing names every tool once, in name order"
    );
    // the complete result object, compactly serialized, outside the JSON-RPC envelope
    let bytes = serde_json::to_string(&result).unwrap().len();
    println!("r6202: {} tools, {bytes} bytes", tools.len());
    assert!(
        bytes <= BUDGET,
        "the full tools/list result is {bytes} bytes, over {BUDGET}"
    );
}

#[test]
fn r6202_null_inputs_still_work() {
    let (_dir, mut c) = session();
    // requests whose optional parameters were nullable at the base: the same reply as without
    let nulls = [
        (
            "rdy_schema",
            json!({"block_type": null, "tool": null}),
            json!({}),
        ),
        (
            "rdy_schema",
            json!({"tool": "rdy_read", "block_type": null}),
            json!({"tool": "rdy_read"}),
        ),
        (
            "rdy_log",
            json!({"limit": null, "verify": null, "max_tokens": null, "page": null}),
            json!({}),
        ),
        (
            "rdy_search",
            json!({"query": "zzz", "ignore_case": null, "types": null, "scope": null}),
            json!({"query": "zzz"}),
        ),
    ];
    for (tool, with_nulls, without) in nulls {
        let a = c.call(tool, with_nulls.clone()).ok();
        let b = c.call(tool, without).ok();
        assert_eq!(a, b, "{tool} {with_nulls}");
    }
    // the listing advertises no null; full help still states it
    let listed = c.tools();
    let log = listed.iter().find(|t| t["name"] == "rdy_log").unwrap();
    assert_eq!(
        log["inputSchema"]["properties"]["limit"],
        json!({"type": "integer"})
    );
    let help = schema_help(&mut c, "rdy_log");
    assert_eq!(
        help["inputSchema"]["properties"]["limit"]["type"],
        json!(["integer", "null"])
    );
}

#[test]
fn r6202_old_descriptions_are_preserved() {
    let (_dir, mut c) = session();
    let mut missing = vec![];
    let mut stale = vec![];
    let mut m5c_seen = [0; REPLACED_IN_M5C.len()];
    let mut rd_seen = [0; REPLACED_IN_READ_DEFAULT.len()];
    for (version, text) in [("0.60.0", DESCRIPTIONS_0600), ("0.61.0", DESCRIPTIONS_0610)] {
        let old = fixture(text);
        assert_eq!(old.len(), TOOLS, "{version}");
        for (tool, descriptions) in old {
            let help = help_text(&c.tool_help(&tool));
            let ruleset = ruleset_text(&tool);
            for sentence in descriptions.iter().flat_map(|d| sentences(d)) {
                let m5c_replaced = REPLACED_IN_M5C
                    .iter()
                    .enumerate()
                    .find(|(_, (t, s, _))| *t == tool && *s == sentence);
                if let Some((i, _)) = m5c_replaced {
                    m5c_seen[i] += 1;
                }
                let rd_replaced = REPLACED_IN_READ_DEFAULT
                    .iter()
                    .enumerate()
                    .find(|(_, (t, s, _))| *t == tool && *s == sentence);
                if let Some((i, _)) = rd_replaced {
                    rd_seen[i] += 1;
                }
                let replaced = REPLACED_IN_0610
                    .iter()
                    .find(|(t, s, _)| version == "0.60.0" && *t == tool && *s == sentence)
                    .or_else(|| m5c_replaced.map(|(_, entry)| entry))
                    .or_else(|| rd_replaced.map(|(_, entry)| entry));
                match replaced {
                    Some((_, _, with)) => {
                        if help.contains(&sentence) {
                            stale.push(format!("{tool}: {sentence}"));
                        }
                        for w in *with {
                            if !help.contains(w) {
                                missing.push(format!("{version} {tool} (replacement): {w}"));
                            }
                        }
                    }
                    None if help.contains(&sentence) || ruleset.contains(&sentence) => {}
                    None => missing.push(format!("{version} {tool}: {sentence}")),
                }
            }
        }
    }
    assert_eq!(
        m5c_seen,
        [2; REPLACED_IN_M5C.len()],
        "each M5c replacement belongs to both signed fixtures"
    );
    assert_eq!(
        rd_seen,
        [2; REPLACED_IN_READ_DEFAULT.len()],
        "each read-default replacement belongs to both signed fixtures"
    );
    assert!(
        missing.is_empty(),
        "sentences in neither full help nor the owning ruleset:\n{}",
        missing.join("\n")
    );
    assert!(
        stale.is_empty(),
        "listed as replaced but still in full help:\n{}",
        stale.join("\n")
    );
}

/// D-1JVRB: full help names the `markdown` op and says how to use it.
#[test]
fn mdw5_the_schema_names_the_op() {
    const ROW: &str = "{\"op\":\"markdown\",\"id\":<doc id or path>,\"markdown\":<the edited Markdown>} rewrites one whole doc from its edited Markdown read, and is the only op of its write. Read the whole doc in one page with rdy_read in markdown format, and keep the anchors and end marks. A block with no anchor is new. A missing anchor deletes that content block or section, and a supporting block is never changed or deleted. A delete is refused while the block's own anchor is still in the text. The write always needs a brief that covers the doc, a draft doc too.";
    let (_dir, mut c) = session();
    let schema = c.call("rdy_schema", json!({})).ok();
    assert_eq!(schema["ops"]["markdown"], ROW, "{}", schema["ops"]);
    let help = schema_help(&mut c, "rdy_write");
    let ops = help["inputSchema"]["properties"]["ops"]["description"]
        .as_str()
        .unwrap();
    assert!(ops.contains(ROW), "{ops}");
    let description = help["description"].as_str().unwrap();
    assert!(
        description.starts_with("Atomic batch write of ops (create, update, move, delete, rebalance, repin, reaffirm; rdy_schema lists them under \"ops\"). "),
        "{description}"
    );
    assert!(
        description.ends_with(" Use the markdown op, alone in its write, to send back the edited Markdown read of one whole doc."),
        "{description}"
    );
}

/// The two reads that default to 1000 tokens say so in full help; 4000 stays where it is true.
#[test]
fn r6202_read_default_budget_is_stated_in_full_help() {
    let (_dir, mut c) = session();
    let text = |c: &mut McpClient, tool: &str| help_text(&c.tool_help(tool));
    let search = text(&mut c, "rdy_search");
    assert!(search.contains("(default 1000)"), "{search}");
    let suspects = text(&mut c, "rdy_suspects");
    assert!(
        suspects.contains("max_tokens defaults to 1000"),
        "{suspects}"
    );
    assert!(suspects.contains("(default 1000)"), "{suspects}");
    for tool in [&search, &suspects] {
        assert!(!tool.contains("default 4000") && !tool.contains("defaults to 4000"));
    }
    for tool in ["rdy_diff", "rdy_query", "rdy_inbox", "rdy_redact"] {
        let t = text(&mut c, tool);
        assert!(t.contains("4000"), "{tool} lost its 4000 default");
    }
}

#[test]
fn r6202_help_matches_cli() {
    let (dir, mut c) = session();
    let describe = |args: &[&str]| {
        let mut cmd = rdy_command();
        cmd.current_dir(dir.path()).arg("mcp").args(args);
        output_within(&mut cmd, Duration::from_secs(60)).expect("rdy mcp --describe ends")
    };
    for tool in c.tools() {
        let name = tool["name"].as_str().unwrap();
        let mcp = schema_help(&mut c, name);
        assert_eq!(mcp["tool"], name);
        let out = describe(&["--describe", name]);
        assert!(out.status.success(), "{name}: {out:?}");
        let cli: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        assert_eq!(cli, mcp, "{name}");
        // the listing's entry is the short caption of the same tool
        assert!(tool["description"].as_str().unwrap().len() < 60, "{name}");
    }
    // outside every project too: it starts no server and opens nothing
    let outside = tempfile::tempdir().unwrap();
    let mut cmd = rdy_command();
    cmd.current_dir(outside.path())
        .args(["mcp", "--describe", "rdy_write"]);
    let out = output_within(&mut cmd, Duration::from_secs(60)).unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        schema_help(&mut c, "rdy_write")
    );
    // the client's full-help helper reads the same JSON
    assert_eq!(c.tool_help("rdy_write"), schema_help(&mut c, "rdy_write"));
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    // an unknown name: the same refusal on both paths
    let unknown = (
        "E_BAD_INPUT",
        "unknown tool rdy_wrte",
        "use a tool name from rdy mcp, or check the name with rdy_schema",
    );
    let e = c.call("rdy_schema", json!({"tool": "rdy_wrte"}));
    let Some(v) = (match &e {
        rdy_qa::mcp::Reply::ToolError(v) => Some(v.clone()),
        _ => None,
    }) else {
        panic!("a tool error: {e:?}");
    };
    assert_eq!(
        (v["code"].as_str(), v["message"].as_str(), v["fix"].as_str()),
        (Some(unknown.0), Some(unknown.1), Some(unknown.2))
    );
    assert_eq!(v["corrected"], json!({"tool": "rdy_write"}));
    let out = describe(&["--json", "--describe", "rdy_wrte"]);
    assert!(!out.status.success());
    let cli: Value = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .expect("a JSON refusal");
    let cli = if cli["error"].is_object() {
        cli["error"].clone()
    } else {
        cli
    };
    assert_eq!(
        (
            cli["code"].as_str(),
            cli["message"].as_str(),
            cli["fix"].as_str()
        ),
        (Some(unknown.0), Some(unknown.1), Some(unknown.2)),
        "{cli}"
    );
    // the exclusive inputs
    let e = c.call(
        "rdy_schema",
        json!({"tool": "rdy_write", "block_type": "decision"}),
    );
    assert_eq!(e.code(), Some("E_BAD_INPUT"), "{e:?}");
    let rdy_qa::mcp::Reply::ToolError(v) = e else {
        unreachable!()
    };
    assert_eq!(
        (v["message"].as_str(), v["fix"].as_str()),
        (
            Some("tool and block_type cannot be used together"),
            Some("pass tool or block_type")
        )
    );
    let out = describe(&["--describe", "rdy_write", "--http-config"]);
    assert!(!out.status.success());
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        all.contains("E_BAD_INPUT")
            && all.contains("--describe cannot be combined with --http-config or --tools")
            && all.contains("run rdy mcp --describe <tool> on its own"),
        "{all}"
    );
}

#[test]
fn r6202_listing_is_byte_stable() {
    let (_d1, mut a) = session();
    let (_d2, mut b) = session();
    let first = serde_json::to_string(&a.tools_result()).unwrap();
    for (i, again) in [a.tools_result(), b.tools_result(), b.tools_result()]
        .iter()
        .enumerate()
    {
        assert_eq!(
            serde_json::to_string(again).unwrap(),
            first,
            "listing {i} differs"
        );
    }
    // a call in between changes nothing
    a.call("rdy_overview", json!({})).ok();
    assert_eq!(serde_json::to_string(&a.tools_result()).unwrap(), first);
}

/// D-6XAC2: on the release binary a listed description is one line of at most 120 bytes and a
/// parameter note at most 30 bytes; every tool's detail comes back through `rdy_schema {tool}`.
#[test]
fn r6202_listed_text_is_short_and_detail_is_retrievable() {
    let (_dir, mut c) = session();
    let listed = c.tools();
    assert_eq!(listed.len(), TOOLS);
    for t in &listed {
        let name = t["name"].as_str().unwrap();
        let d = t["description"].as_str().unwrap_or_default();
        assert!(
            !d.is_empty() && d.len() <= 120 && !d.contains('\n'),
            "{name}: {d:?}"
        );
        let mut found = vec![];
        notes(&t["inputSchema"], &mut found);
        for n in found {
            assert!(n.len() <= 30, "{name} lists a {}-byte note: {n}", n.len());
        }
        let help = schema_help(&mut c, name);
        assert_eq!(help["tool"], json!(name));
        assert!(
            help["description"].as_str().unwrap().len() >= d.len(),
            "{name}: help is shorter than its caption"
        );
    }
}

/// D-6XAC2, D-PJE1F: with a read-only set an unlisted tool still answers, and a success and an
/// error reply are each minified JSON on stdio.
#[test]
fn r6202_unlisted_calls_reply_in_minified_json_on_stdio() {
    let (dir, r) = project();
    drop(r);
    let home = tempfile::tempdir().unwrap();
    let mut c = McpClient::start_with_args(dir.path(), home.path(), &["--tools", "read"]);
    assert!(!c.tools().iter().any(|t| t["name"] == "rdy_write"));
    // no tool runs without a session (E_NO_SESSION), listed or not
    c.call(
        "rdy_session",
        json!({"actor": "agent:r6202", "run": "r1", "role": "reader"}),
    )
    .ok();
    for (tool, args, is_error) in [
        ("rdy_schema", json!({"tool": "rdy_tags"}), false),
        ("rdy_schema", json!({"tool": "rdy_write"}), false),
        ("rdy_schema", json!({"tool": "rdy_no_such_tool"}), true),
    ] {
        let id = c.next_id();
        c.send_raw(
            &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": tool, "arguments": args}})
            .to_string(),
        );
        let v = c.recv(id, rdy_qa::mcp::DEADLINE);
        let text = v["result"]["content"][0]["text"].as_str().expect("text");
        let parsed: Value = serde_json::from_str(text).expect("JSON text");
        assert_eq!(text, parsed.to_string(), "{tool}: not minified");
        assert_eq!(
            v["result"]["isError"] == json!(true),
            is_error,
            "{tool}: {v}"
        );
    }
}
