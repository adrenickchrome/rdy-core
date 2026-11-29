//! The edit ops: new_folder, new_doc, new_profile, new_finding, new_source, new_instruction,
//! keys_assign and edit_block.
use super::*;
use rdy_engine::consequence::write_and_report;
use rdy_engine::instruction_coverage::{
    Addressed, CallCoverage, InstructionAct, after_call, resolving, tool_acts,
};
use rdy_engine::{EditBase, RdyError, ReflectsArg, one_justification_error};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Stage 1 (D-DAXES, O5): the reply `f` gives for an agent session's CLI action with acts
/// `acts`, with the coverage warnings it owes after every other warning, counted through this
/// project's recorder. `proposal`: the reply's `id` is the proposal version it wrote. The
/// session's actor and run and the daemon's shared session marks decide what was held. A human
/// session's action gets no agent-coverage advice. It never changes what the action does.
pub(super) fn covered(
    cx: &OpContext,
    acts: BTreeSet<InstructionAct>,
    proposal: bool,
    f: impl FnOnce() -> Result<Value, RdyError>,
) -> Result<Value, RdyError> {
    let Some(call) = CallCoverage::begin(cx.engine, cx.session, acts) else {
        return f();
    };
    let (out, resolved) = resolving(f);
    let addressed = match &out {
        Ok(v) => Addressed::of(v, proposal, resolved),
        Err(_) => Addressed::Nothing,
    };
    let recorder =
        rdy_engine::kungfu_counts::Recorder::for_project(&cx.engine.root().join(".rdy")).ok();
    let Some(due) = after_call(cx.engine, call, &addressed, recorder.as_ref()) else {
        return out;
    };
    match out {
        Ok(mut v) => {
            // a reply that is not an object cannot carry a warning: every warning stays due
            if v.is_object() {
                let rows = due.rows();
                if let Some(obj) = v.as_object_mut() {
                    match obj.get_mut("warnings").and_then(Value::as_array_mut) {
                        Some(all) => all.extend(rows),
                        None => {
                            obj.insert("warnings".into(), Value::Array(rows));
                        }
                    }
                }
            }
            Ok(v)
        }
        Err(mut e) => {
            e.warnings.get_or_insert_default().extend(due.rows());
            Err(e)
        }
    }
}

/// The acts of a CLI write: write.
fn write_acts() -> BTreeSet<InstructionAct> {
    tool_acts("rdy_write")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewFolderArgs {
    path: String,
    view: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewDocArgs {
    path: String,
    view: Option<String>,
    doc_type: Option<String>,
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewProfileArgs {
    key: String,
    parent: String,
    title: String,
    audience: String,
    select: Vec<String>,
    description: Option<String>,
    trail: Option<bool>,
    view: Option<String>,
}

/// `rdy new finding` (D-Z8P09): a statement and its evidence entries, each `{quote,
/// session_ref?, question?}` or `{source}` with the source as an id, key or path.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewFindingArgs {
    statement: String,
    evidence: Vec<Value>,
    parent: Option<String>,
    view: Option<String>,
}

/// `rdy new source` (D-Z8P09): a release, commit or spec.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewSourceArgs {
    title: String,
    kind: String,
    locator: String,
    version: Option<String>,
    parent: Option<String>,
    view: Option<String>,
}

/// `rdy new instruction` (ain5, D-8X04F): one instruction under a doc or section, with its
/// selectors, an optional lock and its reason.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewInstructionArgs {
    parent: String,
    text: String,
    applies_to: Vec<String>,
    reason: String,
    #[serde(default)]
    locked: bool,
    view: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KeysAssignArgs {
    view: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditBlockArgs {
    yaml: String,
    view: Option<String>,
    /// msw8 (#1064): the version the editor read (the `block` op's `version`); none is current.
    base: Option<String>,
    /// msw8: the conflict the editor read on the block (the `block` op's `conflict`); none is
    /// not conflicted. Read only with `base`.
    conflict: Option<String>,
    brief: Option<String>,
    max_tokens: Option<usize>,
    /// The edit's editorial reason (`rdy edit --reason`).
    reason: Option<String>,
    /// rf8: the edit's `reflects` justification (`rdy edit --reflects`), `{sources?, code?}`.
    reflects: Option<ReflectsArg>,
}

pub(super) fn new_folder(cx: &OpContext, a: NewFolderArgs) -> Result<Value, RdyError> {
    covered(cx, write_acts(), false, || new_folder_uncovered(cx, a))
}

fn new_folder_uncovered(cx: &OpContext, a: NewFolderArgs) -> Result<Value, RdyError> {
    let s = cx.session.clone();
    let view = view_of(&s, a.view);
    let (v, name) = (view.clone(), view.clone());
    let mut out = write_and_report(cx.engine, &v, None, move |r| {
        r.new_folder(&s, &view, &a.path)
    })?;
    out["view"] = json!(name);
    Ok(out)
}

pub(super) fn new_doc(cx: &OpContext, a: NewDocArgs) -> Result<Value, RdyError> {
    covered(cx, write_acts(), false, || new_doc_uncovered(cx, a))
}

fn new_doc_uncovered(cx: &OpContext, a: NewDocArgs) -> Result<Value, RdyError> {
    let s = cx.session.clone();
    let view = view_of(&s, a.view);
    let (v, name) = (view.clone(), view.clone());
    let mut out = write_and_report(cx.engine, &v, None, move |r| {
        r.new_doc(
            &s,
            &view,
            &a.path,
            a.doc_type.as_deref(),
            a.title.as_deref(),
        )
    })?;
    out["view"] = json!(name);
    Ok(out)
}

/// The block type of a publication profile (D-KDFZ3).
const PROFILE_TYPE: &str = "publication_profile";

/// `rdy new profile`: one ordinary `create` of a publication profile through the calling
/// session's write, the same op `rdy_write` takes. Every rule on the write (the profile schema,
/// briefing, consequence, role, view ownership) is the write path's own; nothing is checked or
/// stored here. `trail` is left out of the fields when absent, so the audience's default holds.
pub(super) fn new_profile(cx: &OpContext, a: NewProfileArgs) -> Result<Value, RdyError> {
    covered(cx, write_acts(), false, || new_profile_uncovered(cx, a))
}

fn new_profile_uncovered(cx: &OpContext, a: NewProfileArgs) -> Result<Value, RdyError> {
    let mut fields = serde_json::Map::new();
    fields.insert("key".into(), json!(a.key));
    fields.insert("title".into(), json!(a.title));
    fields.insert("audience".into(), json!(a.audience));
    fields.insert("select".into(), json!(a.select));
    if let Some(d) = a.description {
        fields.insert("description".into(), json!(d));
    }
    if let Some(t) = a.trail {
        fields.insert("trail".into(), json!(t));
    }
    let message = format!("new publication profile {}", a.key);
    let ops = rdy_engine::parse_ops(vec![json!({
        "op": "create",
        "type": PROFILE_TYPE,
        "id": "$profile",
        "parent": a.parent,
        "fields": fields,
    })])?;
    let s = cx.session.clone();
    let view = view_of(&s, a.view);
    let (v, name) = (view.clone(), view.clone());
    let mut out = write_and_report(cx.engine, &v, None, move |r| {
        r.write(
            &s,
            rdy_engine::WriteRequest {
                view,
                ops,
                justification: None,
                message,
            },
        )
    })?;
    out["view"] = json!(name);
    Ok(out)
}

/// One ordinary `create` of `ty` with `fields` under the effective parent through the calling
/// session's write, as `rdy_write` takes it, briefed as `reaffirm` and `repin` are: in one writer
/// closure the parent is resolved (`parent`, else the decision home, with its refusals, else the
/// project root), its briefing fetched and registered, and the write run with that token, so the
/// write's own briefing check passes under a stable parent and nothing moves between the three.
/// Every other rule (the schema and the evidence check, consequences, role, view ownership) is the
/// write path's own. A parent that names no block is not briefed, so the write gives its own
/// refusal; a create at the project root has no parent and needs no briefing (D-P3YD5). No
/// working-copy file is written: both types live only in the store.
fn create_supporting(
    cx: &OpContext,
    ty: &str,
    placeholder: &str,
    fields: serde_json::Map<String, Value>,
    parent: Option<String>,
    view: Option<String>,
    message: String,
) -> Result<Value, RdyError> {
    let op = json!({"op": "create", "type": ty, "id": placeholder, "fields": fields});
    create_briefed(cx, op, parent, view, message)
}

/// The briefed create of [`create_supporting`] for the whole create op `op` (its body and links
/// too), under `parent`.
pub(super) fn create_briefed(
    cx: &OpContext,
    op: Value,
    parent: Option<String>,
    view: Option<String>,
    message: String,
) -> Result<Value, RdyError> {
    covered(cx, write_acts(), false, || {
        create_briefed_uncovered(cx, op, parent, view, message)
    })
}

fn create_briefed_uncovered(
    cx: &OpContext,
    op: Value,
    parent: Option<String>,
    view: Option<String>,
    message: String,
) -> Result<Value, RdyError> {
    let s = cx.session.clone();
    let view = view_of(&s, view);
    let briefs = cx.engine.briefs();
    let (v, name) = (view.clone(), view.clone());
    let mut out = write_and_report(cx.engine, &v, None, move |r| {
        let parent = r.decision_parent(&view, parent.as_deref())?;
        let mut op = op;
        let mut token = None;
        if let Some(parent) = parent {
            op["parent"] = json!(parent);
            let scope = Scope::View(view.clone());
            if let Ok(id) = r.read().resolve_id(&scope, &parent) {
                let briefing =
                    r.read()
                        .brief_ids(&scope, &std::collections::BTreeSet::from([id]), None)?;
                briefing.register(&briefs);
                token = Some(briefing.base.token.clone());
            }
        }
        let ops = rdy_engine::parse_ops(vec![op])?;
        r.write_briefed(
            &s,
            rdy_engine::WriteRequest {
                view,
                ops,
                justification: None,
                message,
            },
            token,
        )
    })?;
    out["view"] = json!(name);
    Ok(out)
}

/// `rdy new finding`: each evidence `source` given as an id, key or path is resolved in the view
/// with the reader's resolver and written as the full reference `{{S-…}}`; everything else is
/// the write's to check.
pub(super) fn new_finding(cx: &OpContext, a: NewFindingArgs) -> Result<Value, RdyError> {
    let view = view_of(cx.session, a.view.clone());
    let mut evidence = a.evidence;
    {
        let st = cx.engine.read();
        let scope = Scope::View(view.clone());
        for entry in &mut evidence {
            let Some(text) = entry.get("source").and_then(Value::as_str) else {
                continue;
            };
            if text.starts_with("{{") {
                continue;
            }
            let id = st.resolve_id(&scope, text)?;
            entry["source"] = json!(format!("{{{{{id}}}}}"));
        }
    }
    let mut fields = serde_json::Map::new();
    fields.insert("statement".into(), json!(a.statement));
    fields.insert("evidence".into(), Value::Array(evidence));
    create_supporting(
        cx,
        "finding",
        "$finding",
        fields,
        a.parent,
        Some(view),
        "new finding".into(),
    )
}

/// `rdy new source`.
pub(super) fn new_source(cx: &OpContext, a: NewSourceArgs) -> Result<Value, RdyError> {
    let mut fields = serde_json::Map::new();
    fields.insert("title".into(), json!(a.title));
    fields.insert("kind".into(), json!(a.kind));
    fields.insert("locator".into(), json!(a.locator));
    if let Some(v) = a.version {
        fields.insert("version".into(), json!(v));
    }
    let message = format!("new source {}", a.title);
    create_supporting(cx, "source", "$source", fields, a.parent, a.view, message)
}

/// `rdy new instruction`: one ordinary `create` of an instruction through the calling session's
/// write, the op `rdy_write` takes: the text as its body, `applies_to`, `locked` only when set,
/// and the reason as its `decided_by` link. It gets no key. The schema, the selector and reason
/// checks, the briefing of the parent and every other rule are the write path's own.
pub(super) fn new_instruction(cx: &OpContext, a: NewInstructionArgs) -> Result<Value, RdyError> {
    let mut fields = serde_json::Map::new();
    fields.insert("applies_to".into(), json!(a.applies_to));
    if a.locked {
        fields.insert("locked".into(), json!(true));
    }
    let op = json!({
        "op": "create",
        "type": "instruction",
        "id": "$instruction",
        "fields": fields,
        "body": a.text,
        "links": {"decided_by": [{"target": a.reason}]},
    });
    create_briefed(cx, op, Some(a.parent), a.view, "new instruction".into())
}

pub(super) fn keys_assign(cx: &OpContext, a: KeysAssignArgs) -> Result<Value, RdyError> {
    let s = cx.session.clone();
    let view = view_of(&s, a.view);
    let (v, name) = (view.clone(), view.clone());
    let mut out = write_and_report(cx.engine, &v, None, move |r| r.assign_keys(&s, &view))?;
    out["view"] = json!(name);
    Ok(out)
}

pub(super) fn edit_block(cx: &OpContext, a: EditBlockArgs) -> Result<Value, RdyError> {
    covered(cx, write_acts(), false, || edit_block_uncovered(cx, a))
}

fn edit_block_uncovered(cx: &OpContext, a: EditBlockArgs) -> Result<Value, RdyError> {
    check_max_tokens(a.max_tokens)?;
    let s = cx.session.clone();
    let view = view_of(&s, a.view);
    let (yaml, brief, max_tokens, v) = (a.yaml, a.brief, a.max_tokens, view.clone());
    let (base, conflict, reason) = (a.base, a.conflict, a.reason);
    // one justification, then the raw object's own shape
    if a.reflects.is_some() && reason.as_deref().is_some_and(|r| !r.trim().is_empty()) {
        return Err(one_justification_error());
    }
    let reflects = a.reflects.map(ReflectsArg::input).transpose()?;
    write_and_report(cx.engine, &v, max_tokens, move |r| {
        let base = base.as_deref().map(|version| EditBase {
            version,
            conflict: conflict.as_deref(),
        });
        r.edit_yaml_at(&s, &view, &yaml, base, brief, reason.as_deref(), reflects)
    })
}
