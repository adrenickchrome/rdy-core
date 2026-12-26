//! Compact tool discovery and full tool help (D-6XAC2, D-S033V).
//!
//! The server keeps one router. `tools/list` shows a projected copy of its metadata: each tool's
//! short caption, and an input schema with the long parameter notes, the shared parameters'
//! notes, `$schema`, `default: null`, integer width formats and null arms taken out. The full,
//! untrimmed metadata stays the router's own: `rdy_schema {tool}` and `rdy mcp --describe <tool>`
//! return it word for word. The projection changes discovery JSON only, never the parser, so
//! every input the full schema accepts is still accepted, an explicit null included.

use rdy_engine::did_you_mean::nearest;
use rdy_engine::{E_BAD_INPUT, RdyError};
use rmcp::model::{JsonObject, Tool};
use serde_json::{Map, Value, json};
use std::sync::{Arc, OnceLock};

/// The most UTF-8 bytes the full `tools/list` result may take, compactly serialized (D-6XAC2).
pub const LISTING_BUDGET: usize = 48_000;

/// The longest parameter description, in UTF-8 bytes, that the listing keeps.
pub const MAX_LISTED_NOTE_BYTES: usize = 30;

/// The longest tool name help looks up, in UTF-8 bytes; a longer name is unknown.
pub const MAX_TOOL_NAME_BYTES: usize = 96;

/// The parameters that four or more tools share (D-6XAC2). The listing gives them no
/// description; `rdy:bootstrap` explains each once. `rdy_session`'s `profile` shares only the
/// name, so it keeps [`SESSION_PROFILE_NOTE`].
pub const SHARED_PARAMS: [&str; 22] = [
    "answer",
    "brief",
    "card_hash",
    "dry_run",
    "evidence",
    "id",
    "intent",
    "kind",
    "kungfu",
    "landing",
    "max_tokens",
    "message",
    "op",
    "out",
    "page",
    "profile",
    "question",
    "reason",
    "remote",
    "scope",
    "session_ref",
    "view",
];

/// The listed note of `rdy_session`'s `profile`, which names an agent's profiles (D-5HE10), not
/// the publication profile that the other tools take.
pub const SESSION_PROFILE_NOTE: &str = "Your agent profiles.";

/// Each tool's listing caption, in tool-name order.
pub const CAPTIONS: [(&str, &str); 65] = [
    ("rdy_accept", "Accept changes into a view."),
    ("rdy_alternatives", "Manage alternative views."),
    ("rdy_answer", "Relay the person's answer to a card."),
    ("rdy_asset", "Add or read a project asset."),
    ("rdy_auth", "Manage sign-in to a hub."),
    ("rdy_brief", "Read a briefing for the work."),
    ("rdy_clone", "Make a project from a dump."),
    ("rdy_compact", "Reclaim unused store space."),
    ("rdy_context", "Read a block with its context and history."),
    ("rdy_coverage", "Read documentation coverage."),
    ("rdy_decide", "Record a decision."),
    ("rdy_diff", "Compare project states."),
    ("rdy_dispute", "Record or resolve a dispute."),
    ("rdy_dump", "Write a verified project dump."),
    ("rdy_export", "Export documentation for reading."),
    ("rdy_hook", "Run a local warning hook."),
    ("rdy_impact", "Find the blocks a change affects."),
    ("rdy_import", "Import project content."),
    ("rdy_inbox", "Read notices for this session."),
    ("rdy_instructions", "Load the rulesets this task needs."),
    ("rdy_intent", "Record the work this session intends."),
    ("rdy_key_bind", "Bind a signing key."),
    ("rdy_key_retire", "Retire a signing key."),
    ("rdy_key_revoke", "Revoke a signing key."),
    ("rdy_key_show", "Read signing-key information."),
    ("rdy_land", "Land an approved proposal."),
    ("rdy_links", "Read a block's links."),
    ("rdy_load", "Load a verified project dump."),
    ("rdy_log", "Read project history."),
    ("rdy_overview", "Read the project overview."),
    ("rdy_pending", "Read the cards that need a person."),
    ("rdy_plan", "Read or update a proposal plan."),
    ("rdy_policy", "Read or change approval policy."),
    ("rdy_propose", "Propose the changes in a view."),
    ("rdy_publication_baseline", "Set a publication's baseline."),
    ("rdy_publication_check", "Check a publication."),
    ("rdy_publish", "Publish a project's documentation."),
    ("rdy_pull", "Pull a delivery from a remote."),
    ("rdy_push", "Push a delivery to a remote."),
    ("rdy_query", "Query the project graph."),
    ("rdy_read", "Read a block or document."),
    ("rdy_redact", "Prepare or inspect content removal."),
    ("rdy_remote", "Manage project remotes."),
    ("rdy_render", "Render the documentation site."),
    ("rdy_resolve", "Resolve a view's conflicts."),
    ("rdy_review", "Read a proposal review."),
    ("rdy_review_next", "Get the next review item."),
    ("rdy_review_submit", "Submit a review."),
    ("rdy_revoke", "Revoke a decision."),
    ("rdy_rule", "Record an instruction or ruleset."),
    ("rdy_schema", "Read block schema or full tool help."),
    ("rdy_search", "Search the project."),
    ("rdy_session", "Set this session's actor, run and role."),
    ("rdy_sign", "Sign a project version."),
    ("rdy_site", "Get the local documentation site."),
    ("rdy_stream_check", "Check a dump stream."),
    ("rdy_supersede", "Replace a decision with a new decision."),
    ("rdy_suspects", "Read blocks whose grounds changed."),
    ("rdy_tag", "Tag a project version on the person's word."),
    ("rdy_tags", "List project tags."),
    ("rdy_tensions", "Read tensions in the project."),
    ("rdy_trace", "Trace a block's grounds and effects."),
    ("rdy_upgrade", "Upgrade a project's store."),
    ("rdy_view", "Manage working views."),
    ("rdy_write", "Write block changes into a view."),
];

/// The integer width formats the listing drops.
const WIDTH_FORMATS: [&str; 3] = ["uint", "uint32", "int64"];

/// The unsigned width formats, whose `minimum: 0` the listing drops as redundant.
const UNSIGNED_FORMATS: [&str; 2] = ["uint", "uint32"];

/// The listing caption of `tool`, or `None` for a name outside the table.
pub fn caption(tool: &str) -> Option<&'static str> {
    CAPTIONS
        .binary_search_by(|(n, _)| n.cmp(&tool))
        .ok()
        .map(|i| CAPTIONS[i].1)
}

/// Every tool's full metadata, as the server's one router registers it, in name order.
pub fn full_tools() -> &'static [Tool] {
    static FULL: OnceLock<Vec<Tool>> = OnceLock::new();
    FULL.get_or_init(crate::server::RdyServer::registered_tools)
}

/// The project server's `tools/list` tools: the compact copy of [`full_tools`], built once, so
/// every call and every session lists the same bytes.
pub fn listing() -> &'static [Tool] {
    static LISTED: OnceLock<Vec<Tool>> = OnceLock::new();
    LISTED.get_or_init(|| full_tools().iter().map(compact).collect())
}

/// The tools `set` lists, in name order: the compact copies of the members of [`listing`]. The
/// full set is [`listing`] itself.
pub fn listing_for(set: &rdy_engine::mcp_tools::ToolSet) -> Vec<Tool> {
    listing()
        .iter()
        .filter(|t| set.lists(&t.name))
        .cloned()
        .collect()
}

/// The listed copy of `tool`: its caption for its description (a tool outside the table keeps
/// none) and its input schema projected by [`compact_schema`], with [`SESSION_PROFILE_NOTE`] on
/// `rdy_session`'s `profile`. Everything else is unchanged.
pub fn compact(tool: &Tool) -> Tool {
    let mut out = tool.clone();
    out.description = caption(&tool.name).map(Into::into);
    let mut schema = compact_schema(&tool.input_schema);
    if tool.name == "rdy_session"
        && let Some(Value::Object(profile)) = schema
            .get_mut("properties")
            .and_then(|p| p.get_mut("profile"))
    {
        profile.insert("description".into(), SESSION_PROFILE_NOTE.into());
    }
    out.input_schema = Arc::new(schema);
    out
}

/// The listed copy of an input schema. It removes `$schema`, `default: null`, the integer width
/// formats `uint`, `uint32` and `int64`, an unsigned type's `minimum: 0`, the null arm of every
/// optional union, the description of each shared top-level parameter, and every description
/// longer than [`MAX_LISTED_NOTE_BYTES`]. Every other keyword stays: nonzero limits, enums,
/// patterns, required lists, object shapes and closed objects.
pub fn compact_schema(schema: &JsonObject) -> JsonObject {
    let mut out = project(schema);
    if let Some(Value::Object(props)) = out.get_mut("properties") {
        for name in SHARED_PARAMS {
            if let Some(Value::Object(p)) = props.get_mut(name) {
                p.remove("description");
            }
        }
    }
    out
}

/// The keywords whose value is one schema.
const SCHEMA_KEYS: [&str; 8] = [
    "items",
    "additionalProperties",
    "not",
    "if",
    "then",
    "else",
    "contains",
    "propertyNames",
];

/// The keywords whose value is a list of schemas.
const SCHEMA_LIST_KEYS: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"];

/// The keywords whose value maps names to schemas.
const SCHEMA_MAP_KEYS: [&str; 5] = [
    "properties",
    "$defs",
    "definitions",
    "patternProperties",
    "dependentSchemas",
];

/// One schema object, projected. Data keywords (`enum`, `const`, `examples`, `required`, a
/// non-null `default`) are copied as they are; only schema-valued keywords are walked.
fn project(schema: &Map<String, Value>) -> Map<String, Value> {
    let format = schema.get("format").and_then(Value::as_str);
    let unsigned = format.is_some_and(|f| UNSIGNED_FORMATS.contains(&f));
    let mut out = Map::new();
    for (k, v) in schema {
        match k.as_str() {
            "$schema" => {}
            "default" if v.is_null() => {}
            "format" if v.as_str().is_some_and(|f| WIDTH_FORMATS.contains(&f)) => {}
            "minimum" if unsigned && v.as_f64() == Some(0.0) => {}
            "description" if v.as_str().is_none_or(|d| d.len() > MAX_LISTED_NOTE_BYTES) => {}
            "type" => {
                out.insert(k.clone(), without_null_type(v));
            }
            key if SCHEMA_KEYS.contains(&key) => {
                out.insert(k.clone(), project_value(v));
            }
            key if SCHEMA_LIST_KEYS.contains(&key) => {
                let arms = match v {
                    Value::Array(arms) => Value::Array(arms.iter().map(project_value).collect()),
                    other => other.clone(),
                };
                out.insert(k.clone(), arms);
            }
            key if SCHEMA_MAP_KEYS.contains(&key) => {
                let map = match v {
                    Value::Object(m) => Value::Object(
                        m.iter()
                            .map(|(n, s)| (n.clone(), project_value(s)))
                            .collect(),
                    ),
                    other => other.clone(),
                };
                out.insert(k.clone(), map);
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    for key in ["anyOf", "oneOf"] {
        drop_null_arm(&mut out, key);
    }
    out
}

/// A schema value projected: an object schema by [`project`], a boolean schema as it is.
fn project_value(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(project(m)),
        other => other.clone(),
    }
}

/// A `type` value without its `"null"` member: one type left is that type alone.
fn without_null_type(v: &Value) -> Value {
    let Value::Array(types) = v else {
        return v.clone();
    };
    let kept: Vec<Value> = types.iter().filter(|t| *t != "null").cloned().collect();
    match kept.as_slice() {
        [] => v.clone(),
        [one] => one.clone(),
        _ => Value::Array(kept),
    }
}

/// Removes the `{"type": "null"}` arm of the union at `key`. One arm left is merged into the
/// parent schema when no keyword of the two overlaps; otherwise it stays a one-arm union.
fn drop_null_arm(schema: &mut Map<String, Value>, key: &str) {
    let Some(Value::Array(arms)) = schema.get(key) else {
        return;
    };
    let null = json!({"type": "null"});
    if !arms.contains(&null) {
        return;
    }
    let kept: Vec<Value> = arms.iter().filter(|a| **a != null).cloned().collect();
    if kept.is_empty() {
        return;
    }
    if let [Value::Object(arm)] = kept.as_slice()
        && arm.keys().all(|k| k != key && !schema.contains_key(k))
    {
        let arm = arm.clone();
        schema.remove(key);
        schema.extend(arm);
        return;
    }
    schema.insert(key.to_string(), Value::Array(kept));
}

/// The full help of one tool: `{tool, description, inputSchema}` from the untrimmed registry,
/// the reply of `rdy_schema {tool}` and the output of `rdy mcp --describe <tool>`. An unknown
/// name, or one longer than [`MAX_TOOL_NAME_BYTES`], is `E_BAD_INPUT`; a known name near it is
/// the refusal's corrected payload.
pub fn help(name: &str) -> Result<Value, RdyError> {
    let found = (name.len() <= MAX_TOOL_NAME_BYTES)
        .then(|| full_tools().iter().find(|t| t.name == name))
        .flatten();
    let Some(tool) = found else {
        return Err(unknown_tool(name));
    };
    Ok(json!({
        "tool": tool.name,
        "description": tool.description,
        "inputSchema": Value::Object(tool.input_schema.as_ref().clone()),
    }))
}

/// The refusal of an unknown tool name, which echoes at most [`MAX_TOOL_NAME_BYTES`] of it.
fn unknown_tool(name: &str) -> RdyError {
    let shown = bounded(name, MAX_TOOL_NAME_BYTES);
    let mut e = RdyError::new(
        E_BAD_INPUT,
        format!("unknown tool {shown}"),
        "use a tool name from rdy mcp, or check the name with rdy_schema",
    );
    if name.len() <= MAX_TOOL_NAME_BYTES {
        let known: Vec<&str> = full_tools().iter().map(|t| t.name.as_ref()).collect();
        if let Some(near) = nearest(name, &known) {
            e.corrected = Some(json!({"tool": near}));
        }
    }
    e
}

/// `text` cut to at most `max` bytes at a character boundary, with `…` when it was cut.
fn bounded(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The refusal of `tool` and `block_type` in one `rdy_schema` call.
pub fn tool_and_block_type() -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        "tool and block_type cannot be used together",
        "pass tool or block_type",
    )
}

/// The UTF-8 bytes of `result`, the complete `tools/list` result object, compactly serialized:
/// the measure [`LISTING_BUDGET`] bounds.
pub fn listing_bytes(result: &Value) -> usize {
    result.to_string().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captions_are_in_name_order() {
        assert!(CAPTIONS.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(SHARED_PARAMS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn bounded_cuts_at_a_character_boundary() {
        assert_eq!(bounded("abc", 3), "abc");
        assert_eq!(bounded("aé", 2), "a…");
    }
}
