//! r6202: compact tool discovery and full tool help (D-6XAC2, D-S033V). The listing is a
//! projected copy of the one router's metadata; full help returns that metadata untrimmed.
use rdy_engine::Rdy;
use rdy_engine::engine::Local;
use rdy_mcp::notify::NotifyHub;
use rdy_mcp::server::{RdyServer, serve};
use rdy_mcp::tool_listing::{
    CAPTIONS, LISTING_BUDGET, MAX_LISTED_NOTE_BYTES, MAX_TOOL_NAME_BYTES, SESSION_PROFILE_NOTE,
    SHARED_PARAMS, caption, compact_schema, full_tools, help, listing,
};
use rdy_mcp::tools::{McpState, SchemaParams, rdy_schema};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn obj(v: Value) -> serde_json::Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("an object"),
    }
}

/// Every keyword in `v` that limits what a schema accepts, with its value, without paths: the
/// multiset a projection must keep. An unsigned type's `minimum: 0` is left out.
fn constraints(v: &Value, out: &mut Vec<String>) {
    const DATA: [&str; 4] = ["enum", "const", "default", "examples"];
    const LIMITS: [&str; 12] = [
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "pattern",
        "enum",
        "const",
        "required",
    ];
    match v {
        Value::Object(m) => {
            let unsigned = matches!(
                m.get("format").and_then(Value::as_str),
                Some("uint" | "uint32")
            );
            for (k, x) in m {
                if LIMITS.contains(&k.as_str()) && !(k == "minimum" && unsigned && x == 0) {
                    out.push(format!("{k}={x}"));
                }
                if k == "additionalProperties" && x == false {
                    out.push("additionalProperties=false".into());
                }
                if k == "properties" || k == "$defs" {
                    if let Value::Object(props) = x {
                        for (name, s) in props {
                            out.push(format!("{k}.{name}"));
                            constraints(s, out);
                        }
                    }
                } else if !DATA.contains(&k.as_str()) {
                    constraints(x, out);
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| constraints(x, out)),
        _ => {}
    }
}

/// Every `description` string inside `v`'s schema keywords, with its path.
fn notes(v: &Value, at: &str, out: &mut Vec<(String, String)>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                match (k.as_str(), x) {
                    ("description", Value::String(d)) => out.push((at.to_string(), d.clone())),
                    ("enum" | "const" | "default" | "examples" | "required", _) => {}
                    ("properties" | "$defs", Value::Object(props)) => {
                        for (name, s) in props {
                            notes(s, &format!("{at}/{k}/{name}"), out);
                        }
                    }
                    _ => notes(x, &format!("{at}/{k}"), out),
                }
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                notes(x, &format!("{at}/{i}"), out);
            }
        }
        _ => {}
    }
}

/// Whether any `type` in `v` names null, or any union holds a null arm.
fn mentions_null(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.iter().any(|(k, x)| match k.as_str() {
            "type" => x == "null" || x.as_array().is_some_and(|a| a.iter().any(|t| t == "null")),
            "default" => x.is_null(),
            "enum" | "const" | "examples" | "required" => false,
            _ => mentions_null(x),
        }),
        Value::Array(a) => a.iter().any(mentions_null),
        _ => false,
    }
}

#[test]
fn r6202_projection_keeps_real_constraints() {
    // a nested optional union, nonzero limits, a required list and closed objects
    let schema = obj(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["ops"],
        "properties": {
            "ops": {"type": "array", "items": true, "minItems": 1, "maxItems": 200,
                "description": "The operations to apply, in order, as one change to the view."},
            "depth": {"type": ["integer", "null"], "format": "int64", "minimum": 1, "maximum": 8},
            "count": {"type": ["integer", "null"], "format": "uint", "minimum": 0, "default": null},
            "small": {"type": "integer", "format": "uint32", "minimum": 2},
            "mode": {"anyOf": [{"$ref": "#/$defs/Mode"}, {"type": "null"}],
                "description": "Short note."},
            "subject": {"anyOf": [{"type": "string", "pattern": "^D-"},
                {"type": "array", "items": {"type": "string"}, "minItems": 2, "maxItems": 2},
                {"type": "null"}]},
            "description": {"type": "string", "maxLength": 4000},
            "fixed": {"const": {"description": "data, not a note"}},
            "view": {"type": ["string", "null"], "description": "A view."},
            "nested": {"anyOf": [{"$ref": "#/$defs/Nested"}, {"type": "null"}]}
        },
        "$defs": {
            "Mode": {"type": "string", "enum": ["a", "b"]},
            "Nested": {"type": "object", "additionalProperties": false, "required": ["code"],
                "properties": {
                    "code": {"type": "string", "minLength": 1},
                    "inner": {"anyOf": [{"$ref": "#/$defs/Mode"}, {"type": "null"}],
                        "default": null}
                }}
        }
    }));
    let out = Value::Object(compact_schema(&schema));
    assert_eq!(
        out,
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["ops"],
            "properties": {
                "ops": {"type": "array", "items": true, "minItems": 1, "maxItems": 200},
                "depth": {"type": "integer", "minimum": 1, "maximum": 8},
                "count": {"type": "integer"},
                "small": {"type": "integer", "minimum": 2},
                "mode": {"$ref": "#/$defs/Mode", "description": "Short note."},
                "subject": {"anyOf": [{"type": "string", "pattern": "^D-"},
                    {"type": "array", "items": {"type": "string"}, "minItems": 2, "maxItems": 2}]},
                "description": {"type": "string", "maxLength": 4000},
                "fixed": {"const": {"description": "data, not a note"}},
                "view": {"type": "string"},
                "nested": {"$ref": "#/$defs/Nested"}
            },
            "$defs": {
                "Mode": {"type": "string", "enum": ["a", "b"]},
                "Nested": {"type": "object", "additionalProperties": false, "required": ["code"],
                    "properties": {
                        "code": {"type": "string", "minLength": 1},
                        "inner": {"$ref": "#/$defs/Mode"}
                    }}
            }
        })
    );
    // every real tool keeps every limit, enum, pattern, required list, property and closed
    // object of its full schema, and loses only notes, nulls and width formats
    assert_eq!(full_tools().len(), 65, "the registered tools");
    for (full, listed) in full_tools().iter().zip(listing()) {
        assert_eq!(full.name, listed.name);
        let (mut want, mut got) = (vec![], vec![]);
        constraints(&Value::Object((*full.input_schema).clone()), &mut want);
        constraints(&Value::Object((*listed.input_schema).clone()), &mut got);
        want.sort();
        got.sort();
        assert_eq!(got, want, "{} lost or gained a constraint", full.name);
        let listed_schema = Value::Object((*listed.input_schema).clone());
        assert!(!mentions_null(&listed_schema), "{} lists a null", full.name);
        let text = listed_schema.to_string();
        for gone in ["$schema", "\"uint\"", "\"uint32\"", "\"int64\""] {
            assert!(!text.contains(gone), "{} lists {gone}", full.name);
        }
        assert_eq!(full.output_schema, listed.output_schema);
        assert_eq!(full.annotations, listed.annotations);
    }
}

#[test]
fn r6202_listing_has_every_caption_and_only_short_notes() {
    let names: Vec<&str> = full_tools().iter().map(|t| t.name.as_ref()).collect();
    let captioned: Vec<&str> = CAPTIONS.iter().map(|(n, _)| *n).collect();
    assert_eq!(
        names, captioned,
        "one caption per registered tool, in name order"
    );
    let listed: Vec<&str> = listing().iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(listed, names, "the listing is in tool-name order");
    for t in listing() {
        assert_eq!(t.description.as_deref(), caption(&t.name), "{}", t.name);
        let schema = Value::Object((*t.input_schema).clone());
        let mut found = vec![];
        notes(&schema, "", &mut found);
        for (at, d) in found {
            assert!(
                d.len() <= MAX_LISTED_NOTE_BYTES,
                "{}{at} lists a {}-byte note",
                t.name,
                d.len()
            );
            for shared in SHARED_PARAMS {
                // D-5HE10: rdy_session's `profile` shares only the name, and keeps its note
                if t.name == "rdy_session" && shared == "profile" {
                    continue;
                }
                assert_ne!(at, format!("/properties/{shared}"), "{}: {d}", t.name);
            }
        }
    }
    // a short note of a parameter no four tools share stays; a long one stays in full help
    let export = help("rdy_export").unwrap();
    let listed = listing().iter().find(|t| t.name == "rdy_export").unwrap();
    let full_notes = {
        let mut v = vec![];
        notes(&export["inputSchema"], "", &mut v);
        v
    };
    assert!(
        full_notes
            .iter()
            .any(|(_, d)| d.len() > MAX_LISTED_NOTE_BYTES)
    );
    let listed_notes = {
        let mut v = vec![];
        notes(&Value::Object((*listed.input_schema).clone()), "", &mut v);
        v
    };
    for (at, d) in &full_notes {
        let kept = listed_notes.iter().any(|(a, x)| a == at && x == d);
        let short = d.len() <= MAX_LISTED_NOTE_BYTES;
        let shared = SHARED_PARAMS
            .iter()
            .any(|s| *at == format!("/properties/{s}"));
        assert_eq!(kept, short && !shared, "rdy_export{at}: {d}");
    }
}

#[test]
fn r6202_help_is_the_untrimmed_registry() {
    for t in full_tools() {
        let h = help(&t.name).unwrap();
        assert_eq!(
            h,
            json!({
                "tool": t.name,
                "description": t.description,
                "inputSchema": Value::Object((*t.input_schema).clone()),
            })
        );
    }
    // full help keeps the full router's schema, nulls and notes included
    let read = help("rdy_read").unwrap();
    assert_eq!(
        read["inputSchema"]["properties"]["format"]["type"],
        json!(["string", "null"])
    );
    assert!(read["inputSchema"]["$schema"].is_string());
    assert!(read["description"].as_str().unwrap().len() > 500);
    // an unknown name, with the nearest known name as the corrected payload
    let e = help("rdy_wrte").unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            "E_BAD_INPUT",
            "unknown tool rdy_wrte",
            "use a tool name from rdy mcp, or check the name with rdy_schema"
        )
    );
    assert_eq!(e.corrected, Some(json!({"tool": "rdy_write"})));
    assert_eq!(help("zzzz").unwrap_err().corrected, None);
    // a name over the cap is unknown, echoed cut at a character boundary
    let long = format!("rdy_write{}", "é".repeat(60));
    assert!(long.len() > MAX_TOOL_NAME_BYTES);
    let e = help(&long).unwrap_err();
    let shown = e.message.strip_prefix("unknown tool ").unwrap();
    assert!(shown.ends_with('…') && shown.len() <= MAX_TOOL_NAME_BYTES + '…'.len_utf8());
    assert!(long.starts_with(shown.trim_end_matches('…')));
    assert_eq!(e.corrected, None);
}

#[test]
fn r6202_schema_tool_parameter_and_its_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let rdy = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let mut st = McpState::new(Arc::new(Local::new(rdy)));
    let p = |tool: Option<&str>, block_type: Option<&str>| SchemaParams {
        block_type: block_type.map(str::to_string),
        tool: tool.map(str::to_string),
    };
    assert_eq!(
        rdy_schema(&mut st, p(Some("rdy_write"), None)).unwrap(),
        help("rdy_write").unwrap()
    );
    let e = rdy_schema(&mut st, p(Some("rdy_write"), Some("decision"))).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            "E_BAD_INPUT",
            "tool and block_type cannot be used together",
            "pass tool or block_type"
        )
    );
    let e = rdy_schema(&mut st, p(Some("rdy_nope"), None)).unwrap_err();
    assert_eq!(e.message, "unknown tool rdy_nope");
    // without tool the reply is the block-type reference, as before
    assert!(rdy_schema(&mut st, p(None, None)).unwrap()["types"].is_array());
    assert_eq!(
        rdy_schema(&mut st, p(None, Some("decision"))).unwrap()["type"],
        "decision"
    );
}

/// The raw `tools/list` result line of a fresh in-process session, `n` times over.
async fn listings(n: usize) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let rdy = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let server = RdyServer::new(Arc::new(Local::new(rdy)), None, NotifyHub::new());
    let (client, end) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(end);
    tokio::spawn(serve(server, sr, sw));
    let (r, mut w) = tokio::io::split(client);
    let mut r = BufReader::new(r);
    let mut lines = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "r6202", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    ];
    for i in 0..n {
        lines.push(json!({"jsonrpc": "2.0", "id": 2 + i, "method": "tools/list", "params": {}}));
    }
    for l in lines {
        w.write_all(format!("{l}\n").as_bytes()).await.unwrap();
    }
    let mut out = vec![];
    while out.len() < n {
        let mut line = String::new();
        assert!(
            r.read_line(&mut line).await.unwrap() > 0,
            "the server closed"
        );
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["id"].as_u64().is_some_and(|id| id >= 2) {
            out.push(v["result"].to_string());
        }
    }
    out
}

#[tokio::test]
async fn r6202_in_process_listing_fits_and_repeats() {
    let mut all = listings(2).await;
    all.extend(listings(1).await);
    assert!(
        all.windows(2).all(|w| w[0] == w[1]),
        "the same bytes each time"
    );
    let result: Value = serde_json::from_str(&all[0]).unwrap();
    assert_eq!(result["tools"].as_array().unwrap().len(), 65);
    let bytes = all[0].len();
    assert!(
        bytes <= LISTING_BUDGET,
        "the listing is {bytes} bytes, over {LISTING_BUDGET}"
    );
}

/// r64010: the `tool` parameter of rdy_schema is described on one line, with no line break.
#[test]
fn r64010_schema_tool_description_has_no_line_break() {
    let t = full_tools()
        .iter()
        .find(|t| t.name.as_ref() == "rdy_schema")
        .expect("rdy_schema is registered");
    let schema = Value::Object((*t.input_schema).clone());
    let d = schema["properties"]["tool"]["description"]
        .as_str()
        .expect("the tool parameter has a description");
    assert!(!d.contains('\n'), "no line break: {d:?}");
    assert_eq!(
        d,
        "One tool's full help: its whole description and input schema, as `rdy mcp --describe` prints them. Not with block_type."
    );
}

/// r64010: the W_KUNGFU row names every case the warning covers.
#[test]
fn r64010_kungfu_row_names_every_case() {
    let row = rdy_mcp::tools::ERROR_ROWS
        .iter()
        .find(|(c, _, _)| *c == "W_KUNGFU")
        .expect("a W_KUNGFU row");
    assert_eq!(
        row.1,
        "A call or an instructions reply lacks the current value of a ruleset, or a ruleset that covers the call is not loaded. The call still runs. The warning names the ruleset to load again."
    );
    assert_eq!(
        row.2,
        "Call rdy_instructions and load the ruleset named by the warning."
    );
}

/// D-6XAC2: a listed description is one line of at most 120 bytes; the detail is in full help.
#[test]
fn r6202_listed_descriptions_are_one_short_line_and_help_keeps_the_detail() {
    for t in listing() {
        let d = t.description.as_deref().unwrap_or_default();
        assert!(
            !d.is_empty() && d.len() <= 120,
            "{} lists a {}-byte description",
            t.name,
            d.len()
        );
        assert!(!d.contains('\n'), "{} description has a line break", t.name);
        let full = help(&t.name).expect("help for a listed tool");
        assert!(
            full["description"]
                .as_str()
                .is_some_and(|f| f.len() >= d.len()),
            "{}: full help is not at least the caption",
            t.name
        );
    }
}

/// D-5HE10: the published schema of `rdy_session` lists `profile` as a list of strings, in full
/// help and in the listing.
#[test]
fn ap74_t4_the_schema_lists_profile() {
    let full = help("rdy_session").unwrap();
    let p = &full["inputSchema"]["properties"]["profile"];
    assert_eq!(p["type"], json!(["array", "null"]), "{p}");
    assert_eq!(p["items"], json!({"type": "string"}), "{p}");
    assert_eq!(
        p["description"],
        "The profiles of this agent, such as reviewer: each ruleset with a matching profile:<name> selector arrives in full from rdy_instructions. [] clears them."
    );
    let listed = listing().iter().find(|t| t.name == "rdy_session").unwrap();
    assert_eq!(
        listed.input_schema["properties"]["profile"],
        json!({"type": "array", "items": {"type": "string"}, "description": "Your agent profiles."})
    );
    assert_eq!(listed.input_schema["required"], json!(["actor"]));
}

/// D-5HE10, D-6XAC2: `profile` is a shared name of the publication profile. `rdy_session`'s
/// keeps a short note of its own, and no other tool's gains one.
#[test]
fn ap74_t4_the_listing_note_is_not_the_publication_one() {
    assert_eq!(SESSION_PROFILE_NOTE, "Your agent profiles.");
    assert!(SESSION_PROFILE_NOTE.len() <= MAX_LISTED_NOTE_BYTES);
    let mut noted = vec![];
    let mut bare = 0;
    for t in listing() {
        let props = t.input_schema.get("properties");
        let Some(p) = props.and_then(|p| p.get("profile")) else {
            continue;
        };
        match p.get("description") {
            Some(d) => noted.push((t.name.to_string(), d.clone())),
            None => bare += 1,
        }
    }
    assert_eq!(
        noted,
        [("rdy_session".to_string(), json!("Your agent profiles."))]
    );
    assert_eq!(bare, 5, "the publication profile's tools carry no note");
    let full = help("rdy_session").unwrap();
    assert!(
        !full["inputSchema"]["properties"]["profile"]
            .to_string()
            .contains("publication")
    );
}

/// D-EQ96Q: every tool that a ruleset covers lists `kungfu` as an optional string,
/// `rdy_instructions` as an optional list of strings, and `rdy_session` lists none.
#[test]
fn ap74_t6_every_tool_with_a_ruleset_lists_it_and_rdy_session_does_not() {
    let mut strings = 0;
    for (full, listed) in full_tools().iter().zip(listing()) {
        let name = full.name.as_ref();
        let help = help(name).unwrap();
        let in_help = help["inputSchema"]["properties"].get("kungfu");
        let in_list = listed
            .input_schema
            .get("properties")
            .and_then(|p| p.get("kungfu"));
        let covered = rdy_engine::kungfu::policy(name).is_some_and(|p| p.ruleset.is_some());
        let (want_help, want_list) = if name == "rdy_instructions" {
            (
                Some(json!({"type": "array", "items": {"type": "string"},
                    "description": "The kungfu values you hold, one for each ruleset you loaded."})),
                Some(json!({"type": "array", "items": {"type": "string"}})),
            )
        } else if covered {
            strings += 1;
            (
                Some(json!({"type": "string",
                    "description": "The kungfu value of the ruleset that covers this tool, from rdy_instructions."})),
                Some(json!({"type": "string"})),
            )
        } else {
            assert_eq!(name, "rdy_session");
            (None, None)
        };
        assert_eq!(in_help, want_help.as_ref(), "{name} full help");
        assert_eq!(in_list, want_list.as_ref(), "{name} listing");
        for schema in [
            &help["inputSchema"],
            &Value::Object((*listed.input_schema).clone()),
        ] {
            assert_eq!(schema["additionalProperties"], json!(false), "{name}");
            assert!(
                !schema["required"]
                    .as_array()
                    .is_some_and(|r| r.contains(&json!("kungfu"))),
                "{name} requires it"
            );
        }
    }
    assert_eq!(strings, 63);
}

/// D-6XAC2: `kungfu` is a shared parameter, so the listing gives it no note, and the listing with
/// it stays in its budget.
#[tokio::test]
async fn ap74_t6_the_listing_stays_in_its_budget() {
    assert!(SHARED_PARAMS.contains(&"kungfu"));
    let result: Value = serde_json::from_str(&listings(1).await[0]).unwrap();
    let listed = result["tools"].as_array().unwrap();
    let with: Vec<&Value> = listed
        .iter()
        .filter_map(|t| t["inputSchema"]["properties"].get("kungfu"))
        .collect();
    assert_eq!(with.len(), 64);
    assert!(with.iter().all(|p| p.get("description").is_none()));
    let bytes = rdy_mcp::tool_listing::listing_bytes(&result);
    assert!(
        bytes <= LISTING_BUDGET,
        "the listing is {bytes} bytes, over {LISTING_BUDGET}"
    );
}
