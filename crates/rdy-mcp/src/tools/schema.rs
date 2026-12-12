//! rdy_schema: the schema and the write reference.

use super::*;
use crate::view_tools;
use rdy_engine::*;
use rdy_schema::{BodyRule, Trait};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SchemaParams {
    /// Describe one block type; omit to list all types.
    pub block_type: Option<String>,
    /// One tool's full help: its whole description and input schema, as `rdy mcp --describe` prints them. Not with block_type.
    pub tool: Option<String>,
}

pub fn rdy_schema(st: &mut McpState, p: SchemaParams) -> Result<Value, RdyError> {
    // D-6XAC2: full help reads the untrimmed registry, the same JSON as `rdy mcp --describe`
    match (&p.tool, &p.block_type) {
        (Some(_), Some(_)) => return Err(crate::tool_listing::tool_and_block_type()),
        (Some(tool), None) => return crate::tool_listing::help(tool),
        _ => {}
    }
    let st_ = st.engine.read();
    let pack = st_.pack();
    let traits = |ts: &std::collections::BTreeSet<Trait>| {
        ts.iter()
            .map(|t| format!("{t:?}").to_lowercase())
            .collect::<Vec<_>>()
    };
    match p.block_type {
        Some(t) => {
            let def = pack.block_types.get(&t).ok_or_else(|| {
                RdyError::new(
                    E_BAD_INPUT,
                    format!("unknown block type {t:?}"),
                    "call rdy_schema without block_type to list types",
                )
            })?;
            let fields: serde_json::Map<String, Value> = def.fields.iter().map(|(k, f)| (k.clone(), json!({"kind": format!("{:?}", f.kind).to_lowercase(), "required": f.required, "values": f.values}))).collect();
            let example_fields: serde_json::Map<String, Value> = def
                .fields
                .iter()
                .filter(|(_, f)| f.required)
                .map(|(k, f)| {
                    (
                        k.clone(),
                        f.values.first().map(|v| json!(v)).unwrap_or(json!("…")),
                    )
                })
                .collect();
            let mut example = json!({"op": "create", "type": t, "parent": "<section id>", "fields": example_fields});
            if def.body == BodyRule::Required {
                example["body"] = json!("…");
            }
            // rf5: a finding's and a source's example is a valid write, with no parent (the text
            // guide says they go to the decision home, or the project root)
            if let Some(fields) = supporting_example(&t) {
                example = json!({"op": "create", "type": t, "fields": fields});
            }
            // ain1: an instruction's example is a valid write with its selectors and reason
            if t == rdy_schema::instruction::INSTRUCTION {
                example = instruction_example();
            }
            let mut out = json!({"type": t, "prefix": def.prefix, "class": pack.class_of(&t).as_str(), "traits": traits(&def.traits), "body": format!("{:?}", def.body).to_lowercase(), "fields": fields, "children": def.children, "example": example});
            out["links"] = json!({"shape": LINK_SHAPE, "example": link_example(), "update": LINK_UPDATE, "kinds": pack.link_types});
            if rdy_model::tree::is_tree_type(&t) {
                out["example"]["parent"] = json!("<folder id or path; omit for the top level>");
                out["name_rules"] = json!(NAME_RULES);
            }
            if t == rdy_schema::instruction::INSTRUCTION {
                out["instruction"] = json!(INSTRUCTION_DOC);
                out["required_doc"] =
                    json!({"rule": REQUIRED_DOC_RULE, "example": required_doc_example()});
            }
            // trk1: fields that stay writable on an accepted or rejected decision
            if !def.tracking.is_empty() {
                out["tracking"] = json!(def.tracking);
            }
            Ok(out)
        }
        None => {
            let entity_types: Vec<&String> = pack
                .block_types
                .iter()
                .filter(|(_, d)| d.traits.contains(&Trait::Defines))
                .map(|(n, _)| n)
                .collect();
            Ok(json!({
                "pack": pack.name,
                "types": pack.block_types.iter().map(|(n, d)| {
                    let mut row = json!({"type": n, "prefix": d.prefix, "class": pack.class_of(n).as_str(), "traits": traits(&d.traits)});
                    if !d.tracking.is_empty() {
                        row["tracking"] = json!(d.tracking);
                    }
                    row
                }).collect::<Vec<_>>(),
                "link_types": pack.link_types,
                "areas": pack.areas.iter().map(|(n, a)| json!({"name": n, "description": a.description, "paths": a.paths})).collect::<Vec<_>>(),
                "link_shape": {"shape": LINK_SHAPE, "example": link_example(), "update": LINK_UPDATE},
                "ops": WRITE_OPS.iter().map(|(n, s)| (n.to_string(), json!(s))).collect::<serde_json::Map<_, _>>(),
                "views": view_tools::SCHEMA_DOC,
                "intents": crate::intent_tools::INTENT_DOC,
                "alternatives": crate::alt_tools::ALT_DOC,
                "tensions": rdy_engine::tensions::api::TENSIONS_DOC,
                "reviews": rdy_engine::semantic::api::REVIEWS_DOC,
                "checks": checks_doc(),
                "inbox": format!("{} {}", rdy_engine::inbox::api::INBOX_DOC, super::inbox::INBOX_PERSON_DOC),
                "decisions": {"home": st_.decisions_home(), "rule": DECISIONS_RULE},
                "entities": {"types": entity_types, "rule": ENTITY_RULE},
                "limits": {"ops_per_write": MAX_OPS_PER_WRITE, "request_bytes": MAX_REQUEST_BYTES, "asset_bytes": MAX_ASSET_BYTES, "asset_bytes_stdio": MAX_ASSET_BYTES_STDIO, "max_tokens": MAX_TOKENS_LIMIT, "socket_line_bytes": MAX_REQUEST_BYTES, "transport": TRANSPORT_NOTE},
                "errors": ERROR_ROWS.iter().map(|(c, w, f)| (c.to_string(), json!({"when": w, "fix": f}))).collect::<serde_json::Map<_, _>>(),
                "doc_types": pack.doc_types.iter().map(|(n, d)| json!({"doc_type": n, "skeleton": d.skeleton.iter().map(|s| json!({"title": s.title, "required": s.required})).collect::<Vec<_>>()})).collect::<Vec<_>>(),
                "text": TEXT_RULES,
                "edit_loop": EDIT_LOOP_DOC,
                "change_plan": {"rule": CHANGE_PLAN_DOC, "examples": change_plan_examples()},
                "brief": BRIEF_DOC,
                "consequences": CONSEQUENCES_DOC,
                "signing": SIGNING_DOC,
                "diff": rdy_engine::diff_request::DIFF_DOC,
                "filter": rdy_schema::filter::FILTER_GUIDE,
                "query": rdy_schema::query::QUERY_GUIDE,
            }))
        }
    }
}

/// `rdy_schema`'s `checks` key (D-JQD5X): every check with its stages. `stages` reads the stage
/// registry of the deterministic checks; `agent` reads the catalogue of the eight authoring
/// checks, each in no stage; `rules` is the pack rule contract (D-HZYK0): its two tests, and
/// the fixed limits of a module rule (D-ZRXY0, D-WV7ZS).
fn checks_doc() -> Value {
    use rdy_engine::check::rules::MODULE_LIMITS;
    use rdy_engine::check::{AGENT_CHECKS, STAGE_CHECKS};
    json!({
        "stages": STAGE_CHECKS
            .iter()
            .map(|c| json!({"name": c.name, "stages": c.stages}))
            .collect::<Vec<_>>(),
        "agent": AGENT_CHECKS
            .iter()
            .map(|c| json!({"name": c.name, "subject": c.subject, "stages": [], "verdicts": c.verdicts}))
            .collect::<Vec<_>>(),
        "rules": {
            "max": rdy_schema::MAX_RULES,
            "grammar": "filter",
            "severity": ["advisory", "blocking"],
            "default_severity": "advisory",
            "tests": ["filter", "module"],
            "module": MODULE_LIMITS,
        },
    })
}
