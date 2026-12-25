//! Instruction coverage, stage 1 (D-DAXES, D-FPHWP, D-4W1ZR, D-SDSV2, D-ME2HD; O5, O12): which
//! stored rulesets cover an action, and which of them the acting agent session never held.
//!
//! A ruleset covers an action when one of its instructions has a selector that matches the
//! action's act, the type of a block it addresses or an area of that block ([`covering`]). The
//! selectors are the `act:`, `type:` and `area:` forms, read with the one selector check
//! (`rdy_schema::instruction::selector_ok`): an invalid selector matches nothing, and an
//! `all` selector creates no coverage (O12). Built-in rulesets have no selectors, so they cover
//! nothing. This is a coverage map, never a permission check: nothing here refuses a call.
//!
//! Stage 3 (D-CDC9J): a tool call that a harness is about to make is covered by the `path:`
//! selectors that match a file an edit names, or the `command:` selectors that match a part of
//! a shell command ([`covering_tool`]); no other selector matches it, and neither form matches an
//! rdy action. [`uncovered`] is the query behind the rules hook's note.
//!
//! A `profile:` selector (D-5HE10) names an agent's profile, not an action or a call: it matches
//! neither.
//!
//! An agent session's action gets one `W_KUNGFU` row for each covering ruleset it never held
//! ([`advisory`]), once per ruleset per session, and one `not_loaded` count each call
//! ([`count_not_loaded`]). A proposal freezes the covering rulesets its proposing session never
//! held as the card fact `Instruction coverage` ([`fact_value`]); a fresh assessment copies the
//! fact as stored. No instruction text is ever part of a row, a count or a fact.
use crate::Materialized;
use crate::engine::Engine;
use crate::error::{E_INTERNAL, RdyError};
use crate::instructions::{
    self, BOUNDS, Caller, Contribution, Inventory, Layer, LoadRequest, MenuEntry, PersonHost,
    PersonPlace,
};
use crate::kungfu_counts::{Case, MAX_OBSERVATIONS, Observation, Recorder};
use crate::kungfu_session::SessionRegistry;
use crate::read_state::ReadState;
use crate::session::{Scope, Session};
use rdy_model::assessment::MAX_TEXT_BYTES;
use rdy_model::{Block, BlockId, Hash, Op, Proposal, decision};
use rdy_schema::Glob;
use rdy_schema::instruction::{ACTS, ALL, command_parts, command_starts_with, selector_ok};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The acts an `act:` selector names (D-4W1ZR), in the order of
/// `rdy_schema::instruction::ACTS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InstructionAct {
    Write,
    Decide,
    Propose,
    Relay,
    Review,
    Publish,
    Redact,
}

impl InstructionAct {
    /// Every act, in selector order.
    pub const ALL: [InstructionAct; 7] = [
        InstructionAct::Write,
        InstructionAct::Decide,
        InstructionAct::Propose,
        InstructionAct::Relay,
        InstructionAct::Review,
        InstructionAct::Publish,
        InstructionAct::Redact,
    ];

    /// The word an `act:` selector writes.
    pub fn word(self) -> &'static str {
        ACTS[self as usize]
    }

    /// The act an `act:` selector's word names.
    pub fn parse(word: &str) -> Option<InstructionAct> {
        InstructionAct::ALL.into_iter().find(|a| a.word() == word)
    }
}

/// What one action is, for coverage: its acts and the (type, area) pairs of the blocks it
/// addresses. A block in several areas gives one pair per area; a block in none gives one pair
/// with an empty area.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoverageInput {
    pub acts: BTreeSet<InstructionAct>,
    pub blocks: Vec<(String, String)>,
}

impl CoverageInput {
    /// Whether nothing in it can match a selector.
    pub fn is_empty(&self) -> bool {
        self.acts.is_empty() && self.blocks.is_empty()
    }
}

/// The most (type, area) pairs one action collects: the assessment's row bound.
pub const MAX_PAIRS: usize = rdy_model::assessment::MAX_ROWS;

/// The acts of tool `tool` (O5): a closed coverage map, never a permission check. `relay` is
/// added by the caller when the existing relay parser yields a relay. `rdy_session`,
/// `rdy_instructions` and every other tool have none.
pub fn tool_acts(tool: &str) -> BTreeSet<InstructionAct> {
    use InstructionAct::*;
    let acts: &[InstructionAct] = match tool {
        "rdy_write" | "rdy_rule" | "rdy_intent" | "rdy_accept" | "rdy_asset" | "rdy_import"
        | "rdy_resolve" => &[Write],
        "rdy_decide" | "rdy_supersede" | "rdy_revoke" => &[Write, Decide],
        "rdy_propose" => &[Propose],
        "rdy_review" | "rdy_review_next" | "rdy_review_submit" => &[Review],
        "rdy_publish" => &[Publish],
        "rdy_redact" => &[Redact],
        _ => &[],
    };
    acts.iter().copied().collect()
}

/// What a tool call that a harness is about to make names, as the `path:` and `command:`
/// selectors read it (D-CDC9J "Selector forms").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolInput {
    /// The files an edit names, each relative to the project root or the registered worktree
    /// that holds it, `/`-separated.
    paths: Vec<String>,
    /// The parts of a shell command, each its words.
    commands: Vec<Vec<String>>,
}

impl ToolInput {
    /// The input of a call in the project at `root` that names the files `paths` (absolute) and
    /// runs the shell command line `command`. A path outside the project and its worktrees is
    /// dropped.
    pub fn read(root: &Path, paths: &[String], command: Option<&str>) -> ToolInput {
        ToolInput {
            paths: crate::hooks::relative_paths(root, paths),
            commands: command
                .map(|line| {
                    command_parts(line)
                        .into_iter()
                        .map(|words| words.into_iter().map(str::to_string).collect())
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Whether nothing in it can match a selector.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.commands.is_empty()
    }
}

/// The selector matcher of one action or tool call.
enum Matcher<'a> {
    /// An rdy action: its acts, and its distinct types and non-empty areas.
    Action {
        acts: &'a BTreeSet<InstructionAct>,
        types: BTreeSet<&'a str>,
        areas: BTreeSet<&'a str>,
    },
    /// A harness's tool call: its relative paths, and its command parts.
    Tool {
        paths: &'a [String],
        commands: Vec<Vec<&'a str>>,
    },
}

impl<'a> Matcher<'a> {
    fn action(input: &'a CoverageInput) -> Matcher<'a> {
        Matcher::Action {
            acts: &input.acts,
            types: input.blocks.iter().map(|(t, _)| t.as_str()).collect(),
            areas: input
                .blocks
                .iter()
                .map(|(_, a)| a.as_str())
                .filter(|a| !a.is_empty())
                .collect(),
        }
    }

    fn tool(input: &'a ToolInput) -> Matcher<'a> {
        Matcher::Tool {
            paths: &input.paths,
            commands: input
                .commands
                .iter()
                .map(|words| words.iter().map(String::as_str).collect())
                .collect(),
        }
    }

    /// Whether `selector` matches: a valid selector (O12: never `all`) of a form this subject
    /// has, which names an act, type or area of the action, or a path or command of the call.
    fn matches(&self, selector: &str) -> bool {
        if selector == ALL || !selector_ok(selector) {
            return false;
        }
        let Some((form, value)) = selector.split_once(':') else {
            return false;
        };
        match (self, form) {
            (Matcher::Action { acts, .. }, "act") => {
                InstructionAct::parse(value).is_some_and(|a| acts.contains(&a))
            }
            (Matcher::Action { types, .. }, "type") => types.contains(value),
            (Matcher::Action { areas, .. }, "area") => areas.contains(value),
            (Matcher::Tool { paths, .. }, "path") => {
                Glob::compile(value).is_ok_and(|g| paths.iter().any(|p| g.matches(p)))
            }
            (Matcher::Tool { commands, .. }, "command") => {
                commands.iter().any(|part| command_starts_with(part, value))
            }
            _ => false,
        }
    }
}

/// The rulesets of `inventory` that cover `input`: those with an instruction one of whose
/// selectors matches. Sorted by UTF-8 bytes and distinct.
pub fn covering(inventory: &Inventory, input: &CoverageInput) -> Vec<String> {
    matched(inventory, &Matcher::action(input))
}

/// [`covering`] for the tool call `input`: its `path:` and `command:` matches.
pub fn covering_tool(inventory: &Inventory, input: &ToolInput) -> Vec<String> {
    matched(inventory, &Matcher::tool(input))
}

fn matched(inventory: &Inventory, m: &Matcher) -> Vec<String> {
    let mut out: Vec<String> = inventory
        .entries()
        .iter()
        .filter(|e| {
            e.rows
                .iter()
                .any(|r| r.selectors.iter().any(|s| m.matches(s)))
        })
        .map(|e| e.handle.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The rulesets of a menu that cover `input`: a menu entry's hints are its rulesets' distinct
/// selectors, so an entry covers when one hint matches. Sorted and distinct.
pub fn covering_menu(menu: &[MenuEntry], input: &CoverageInput) -> Vec<String> {
    matched_menu(menu, &Matcher::action(input))
}

fn matched_menu(menu: &[MenuEntry], m: &Matcher) -> Vec<String> {
    let mut out: Vec<String> = menu
        .iter()
        .filter(|e| e.hints.iter().any(|s| m.matches(s)))
        .map(|e| e.id.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The stored rulesets an agent session can load in one project: this project's layer (the
/// person layer when it is the meta project), its cited layers, and the meta project's menu when
/// the person layer is another project.
pub struct Rulesets {
    stored: Vec<Inventory>,
    person: Option<(PathBuf, Contribution)>,
}

impl Rulesets {
    /// The rulesets of the project at `root` whose captured state is `state`, for `caller`. The
    /// person layer is placed through `host` as an instructions call places it, and another
    /// meta project is read through it. None when any source cannot be read, or when there is
    /// no `host`: without the host's reader the person layer is unknown (the daemon and the
    /// command line always give one), and no coverage is then claimed. The process environment
    /// is never read here, so a host-less engine answers the same on every machine.
    pub fn read(
        state: &ReadState,
        root: &Path,
        host: Option<&dyn PersonHost>,
        caller: &Caller,
    ) -> Option<Rulesets> {
        Rulesets::try_read(state, root, host?, caller).ok()
    }

    /// [`Rulesets::read`] through `host`, with the refusal of the source that cannot be read.
    fn try_read(
        state: &ReadState,
        root: &Path,
        host: &dyn PersonHost,
        caller: &Caller,
    ) -> Result<Rulesets, RdyError> {
        let source = host.locate()?;
        let place = instructions::place_person(Some(root), &source.path)?;
        let mut stored = Vec::with_capacity(2);
        let mut person = None;
        match place {
            PersonPlace::ThisProject => {
                stored.push(instructions::inventory(state, Layer::Person)?);
            }
            PersonPlace::Elsewhere(meta) => {
                stored.push(instructions::inventory(state, Layer::Project)?);
                let part = host.fetch(&meta, &LoadRequest::default(), caller)?;
                if part.layer() != &Layer::Person {
                    return Err(RdyError::new(
                        E_INTERNAL,
                        "the person source is not the person layer",
                        "report this as a bug in the host",
                    ));
                }
                person = Some((meta, part));
            }
            PersonPlace::Missing(_) => {
                stored.push(instructions::inventory(state, Layer::Project)?);
            }
        }
        stored.push(instructions::cited_inventory_with(state, &BOUNDS)?);
        Ok(Rulesets { stored, person })
    }

    /// The rulesets that cover `input`, sorted by UTF-8 bytes and distinct.
    pub fn covering(&self, input: &CoverageInput) -> Vec<String> {
        self.matched(&Matcher::action(input))
    }

    /// The rulesets that cover the tool call `input`, sorted by UTF-8 bytes and distinct.
    pub fn covering_tool(&self, input: &ToolInput) -> Vec<String> {
        self.matched(&Matcher::tool(input))
    }

    fn matched(&self, m: &Matcher) -> Vec<String> {
        let mut out: Vec<String> = self
            .stored
            .iter()
            .flat_map(|inv| matched(inv, m))
            .chain(
                self.person
                    .iter()
                    .flat_map(|(_, part)| matched_menu(part.menu(), m)),
            )
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// The meta project at its configured path, when the person layer is another project: where
    /// its rulesets' counts go.
    pub fn person_meta(&self) -> Option<&Path> {
        self.person.as_ref().map(|(p, _)| p.as_path())
    }
}

/// The (type, area) pairs of `block` in its materialization `m`, into `out` while it holds fewer
/// than [`MAX_PAIRS`].
fn add_pairs(
    st: &ReadState,
    m: &Materialized,
    block: &Block,
    out: &mut BTreeSet<(String, String)>,
) {
    if out.len() >= MAX_PAIRS {
        return;
    }
    let areas = st.areas_in(m, block);
    if areas.is_empty() {
        out.insert((block.block_type.clone(), String::new()));
        return;
    }
    for a in areas {
        if out.len() >= MAX_PAIRS {
            return;
        }
        out.insert((block.block_type.clone(), a));
    }
}

/// The pairs of the blocks `ops` address: a create's prospective block in `new`, a delete's old
/// block in `old`, and both for an update or a move.
fn ops_pairs(
    st: &ReadState,
    old: &Materialized,
    new: &Materialized,
    ops: &[Op],
    out: &mut BTreeSet<(String, String)>,
) {
    for op in ops {
        if out.len() >= MAX_PAIRS {
            return;
        }
        match op {
            Op::Create { block } => add_pairs(st, new, block, out),
            Op::Update { block, .. } => {
                add_pairs(st, new, block, out);
                if let Some(o) = old.get(&block.id) {
                    add_pairs(st, old, o, out);
                }
            }
            Op::Delete { id, .. } => {
                if let Some(o) = old.get(id) {
                    add_pairs(st, old, o, out);
                }
            }
        }
    }
}

/// The pairs of the blocks the changes `changes` address, written between the captured states
/// `before` and `after`: each change's ops against its view in each state (canon when the view
/// was not there before).
pub fn change_pairs(
    before: &ReadState,
    after: &ReadState,
    changes: &[Hash],
) -> Result<Vec<(String, String)>, RdyError> {
    let mut out = BTreeSet::new();
    for h in changes {
        let c = after.reader().change(h)?;
        let scope = Scope::View(c.view.clone());
        let new = after.materialized(&scope)?;
        let old = before
            .materialized(&scope)
            .or_else(|_| before.materialized(&Scope::Canon))?;
        ops_pairs(after, &old, &new, &c.ops, &mut out);
    }
    Ok(out.into_iter().collect())
}

/// The pairs of the blocks `resolved` names, each in the scope it was resolved in: on the
/// captured state `before` the action started on, else (a scope the action opened) on `after`.
/// A block that is in neither is skipped. A stored version read alone gives the pairs taken as
/// it was read.
fn resolved_pairs(
    before: &ReadState,
    after: &ReadState,
    resolved: &Resolved,
) -> Vec<(String, String)> {
    let mut out = BTreeSet::new();
    for seen in &resolved.0 {
        if out.len() >= MAX_PAIRS {
            break;
        }
        match seen {
            Seen::Scoped(scope, id) => {
                for st in [before, after] {
                    if let Ok(m) = st.materialized(scope)
                        && let Some(b) = m.get(id)
                    {
                        add_pairs(st, &m, b, &mut out);
                        break;
                    }
                }
            }
            Seen::Pair(t, a) => {
                out.insert((t.clone(), a.clone()));
            }
        }
    }
    out.into_iter().collect()
}

/// The coverage input of proposal version record `p` (O5): write and propose, decide when an
/// included operation changes a decision block, and redact when an included change carries a
/// removal request; its pairs are the included operations against canon and the canon they
/// would give.
pub fn proposal_input(st: &ReadState, p: &Proposal) -> Result<CoverageInput, RdyError> {
    let changes = crate::gate::changes_of(st, &p.changes)?;
    let ops = crate::gate::applied_ops(&changes, &st.landing_order(&changes));
    let canon = st.materialized(&Scope::Canon)?;
    let next = canon.with(&ops);
    let mut acts = BTreeSet::from([InstructionAct::Write, InstructionAct::Propose]);
    let decides = ops.iter().any(|op| match op {
        Op::Create { block } => block.block_type == decision::DECISION,
        Op::Update { block, .. } => {
            block.block_type == decision::DECISION
                || canon
                    .get(&block.id)
                    .is_some_and(|b| b.block_type == decision::DECISION)
        }
        Op::Delete { id, .. } => canon
            .get(id)
            .is_some_and(|b| b.block_type == decision::DECISION),
    });
    if decides {
        acts.insert(InstructionAct::Decide);
    }
    if !crate::redaction::requests_carried(st, &p.changes)?.is_empty() {
        acts.insert(InstructionAct::Redact);
    }
    let mut pairs = BTreeSet::new();
    ops_pairs(st, &canon, &next, &ops, &mut pairs);
    Ok(CoverageInput {
        acts,
        blocks: pairs.into_iter().collect(),
    })
}

/// The handles of `covering` that `caller` never held in `registry` (none held without one),
/// in their order.
pub fn missing(
    covering: Vec<String>,
    registry: Option<&SessionRegistry>,
    caller: &Caller,
) -> Vec<String> {
    covering
        .into_iter()
        .filter(|h| !registry.is_some_and(|r| r.was_held(caller, h)))
        .collect()
}

/// The code of a coverage warning: the kungfu advisory's.
pub const W_KUNGFU: &str = "W_KUNGFU";
/// The message of a coverage warning.
pub const COVERAGE_MESSAGE: &str = "A ruleset covers this action and has not been loaded.";
/// The most warning rows one reply carries.
pub const MAX_WARNING_ROWS: usize = 8;
/// The most bytes of compact JSON the coverage rows add to one reply.
pub const MAX_ADVISORY_BYTES: usize = 4096;

/// The fix of a coverage warning of ruleset `handle`.
pub fn warning_fix(handle: &str) -> String {
    format!("Call rdy_instructions {{load: [\"{handle}\"]}} and read it.")
}

/// The coverage warning of ruleset `handle`: its handle and no rule text.
pub fn warning(handle: &str) -> Value {
    json!({
        "code": W_KUNGFU,
        "message": COVERAGE_MESSAGE,
        "fix": warning_fix(handle),
        "ruleset": handle,
    })
}

/// The message of the row that counts the warnings a reply leaves for later.
pub fn more_text(count: usize) -> String {
    format!("More covering rulesets are not loaded: {count}.")
}

/// The fix of the count row: the rulesets it leaves out stay due.
pub const COVERAGE_MORE_FIX: &str =
    "Load each named ruleset with rdy_instructions; the next reply names the rest.";

/// The row that counts the `count` warnings a reply leaves for later, with no handle.
pub fn more(count: usize) -> Value {
    json!({"code": W_KUNGFU, "message": more_text(count), "fix": COVERAGE_MORE_FIX})
}

fn row_bytes(v: &Value) -> usize {
    // the row and the comma before it
    instructions::json_len(v) as usize + 1
}

/// The coverage rows one reply carries for `caller`'s `missing` rulesets (sorted): one warning
/// for each ruleset whose warning is due, at most [`MAX_WARNING_ROWS`] and
/// [`MAX_ADVISORY_BYTES`] with the count row, then [`more`] for the due warnings left
/// out, which stay due for the next call. Each warning it returns is marked as sent.
pub fn advisory(registry: &SessionRegistry, caller: &Caller, missing: &[String]) -> Vec<Value> {
    let due: Vec<&String> = missing
        .iter()
        .filter(|h| registry.warning_due(caller, h))
        .collect();
    let mut rows = vec![];
    let mut bytes = 0usize;
    for (i, h) in due.iter().enumerate() {
        if rows.len() == MAX_WARNING_ROWS {
            break;
        }
        let row = warning(h);
        let n = row_bytes(&row);
        let left = due.len() - i - 1;
        let reserve = if left > 0 { row_bytes(&more(left)) } else { 0 };
        if bytes + n + reserve > MAX_ADVISORY_BYTES {
            break;
        }
        bytes += n;
        registry.mark_warned(caller, h);
        rows.push(row);
    }
    let left = due.len() - rows.len();
    if left > 0 {
        rows.push(more(left));
    }
    rows
}

/// Counts one `not_loaded` miss of each of `missing` for `caller`, where its owner counts it: a
/// person ruleset in the meta project `person` names (through `host`), any other in the serving
/// project's `serving` recorder. A failed count changes nothing.
pub fn count_not_loaded(
    missing: &[String],
    caller: &Caller,
    serving: Option<&Recorder>,
    person: Option<(&Path, &dyn PersonHost)>,
) {
    let mut forwarded: Vec<Observation> = vec![];
    for h in missing {
        match person {
            Some(_) if h.starts_with("person:") => {
                if forwarded.len() < MAX_OBSERVATIONS {
                    forwarded.push(Observation {
                        ruleset: h.clone(),
                        case: Case::NotLoaded,
                    });
                }
            }
            _ => {
                if let Some(r) = serving {
                    r.record(&caller.actor, caller.run.as_deref(), h, Case::NotLoaded);
                }
            }
        }
    }
    if let (false, Some((meta, host))) = (forwarded.is_empty(), person) {
        let _ = host.record(meta, caller, &forwarded);
    }
}

/// The note the rules hook adds for the model about ruleset `handle`: its handle and the load
/// call, and no rule text.
pub fn tool_note(handle: &str) -> String {
    format!(
        "rdy: the ruleset {handle} covers this action and has not been loaded. {}",
        warning_fix(handle)
    )
}

/// The line of one coverage row ([`advisory`]) in the rules hook's note.
fn row_note(row: &Value) -> String {
    match row["ruleset"].as_str() {
        Some(handle) => tool_note(handle),
        None => format!(
            "rdy: {} {}",
            row["message"].as_str().unwrap_or_default(),
            row["fix"].as_str().unwrap_or_default()
        ),
    }
}

/// What the paired session of one tool call does not hold ([`uncovered`]).
pub struct Uncovered {
    registry: Arc<SessionRegistry>,
    caller: Caller,
    missing: Vec<String>,
    person: Option<(PathBuf, Arc<dyn PersonHost>)>,
}

impl Uncovered {
    /// The covering rulesets the session does not hold, sorted by UTF-8 bytes.
    pub fn rulesets(&self) -> &[String] {
        &self.missing
    }

    /// The note of each of them, whether or not it went out before. It marks and counts nothing.
    pub fn notes(&self) -> Vec<String> {
        self.missing.iter().map(|h| tool_note(h)).collect()
    }

    /// The call happens: each ruleset is counted as one `not_loaded` miss through its owner
    /// ([`count_not_loaded`]), and the notes still due go out as [`advisory`] rows do, once per
    /// ruleset per session and at most as many as one reply carries.
    pub fn warn(&self, serving: Option<&Recorder>) -> Vec<String> {
        let person = self.person.as_ref().map(|(p, h)| (p.as_path(), h.as_ref()));
        count_not_loaded(&self.missing, &self.caller, serving, person);
        advisory(&self.registry, &self.caller, &self.missing)
            .iter()
            .map(row_note)
            .collect()
    }
}

/// The coverage query of the tool call `input` made by the harness session `harness_session` in
/// `engine`'s project (D-CDC9J "Coverage (stage 3)"): `None` when no agent session is paired
/// with that id ("An unpaired session"), else the covering rulesets the paired session does not
/// hold. A ruleset source that cannot be read is its refusal. It marks and counts nothing:
/// [`Uncovered::warn`] does.
pub fn uncovered(
    engine: &dyn Engine,
    harness_session: &str,
    input: &ToolInput,
) -> Result<Option<Uncovered>, RdyError> {
    let Some(registry) = engine.instruction_sessions() else {
        return Ok(None);
    };
    let Some(caller) = registry.paired(harness_session) else {
        return Ok(None);
    };
    let mut found = Uncovered {
        registry,
        caller,
        missing: vec![],
        person: None,
    };
    if input.is_empty() {
        return Ok(Some(found));
    }
    let host = engine.person_host().ok_or_else(|| {
        RdyError::new(
            E_INTERNAL,
            "this engine reads no person layer",
            "ask the project's daemon",
        )
    })?;
    let sets = Rulesets::try_read(&engine.read(), &engine.root(), host.as_ref(), &found.caller)?;
    found.missing = missing(
        sets.covering_tool(input),
        Some(&found.registry),
        &found.caller,
    );
    found.person = sets.person_meta().map(|p| (p.to_path_buf(), host.clone()));
    Ok(Some(found))
}

/// The name of the card fact (placed right after `Change plan`).
pub const FACT: &str = "Instruction coverage";
/// The fact a card shows when its proposing session held every covering ruleset.
pub const ALL_HELD: &str = "All covering rulesets were held.";
/// The fact a card shows when the covering rulesets could not be read.
pub const UNREADABLE: &str = "Instruction coverage could not be read.";
/// What the fact's list of rulesets the proposing session did not hold starts with.
pub const NOT_HELD: &str = "Not held by the proposing session: ";
/// The domain of the coverage digest.
pub const DIGEST_DOMAIN: &[u8] = b"rdy-instruction-coverage-1\0";
/// The most bytes of the fact's value: its stored line `Instruction coverage: {value}` fits the
/// stored text bound whole.
pub const MAX_FACT_VALUE_BYTES: usize = MAX_TEXT_BYTES - FACT.len() - ": ".len();

/// The digest of the missing handles `missing` (sorted by UTF-8 bytes): [`DIGEST_DOMAIN`], their
/// count, then each one's UTF-8 byte length and bytes, the count and every length unsigned
/// 64-bit little-endian.
pub fn coverage_digest(missing: &[String]) -> Hash {
    let mut bytes = Vec::with_capacity(
        DIGEST_DOMAIN.len() + 8 + missing.iter().map(|h| h.len() + 8).sum::<usize>(),
    );
    bytes.extend_from_slice(DIGEST_DOMAIN);
    bytes.extend_from_slice(&(missing.len() as u64).to_le_bytes());
    for h in missing {
        bytes.extend_from_slice(&(h.len() as u64).to_le_bytes());
        bytes.extend_from_slice(h.as_bytes());
    }
    Hash::of(&bytes)
}

/// The value of the fact for the covering rulesets the proposing session did not hold
/// (`missing`), or [`UNREADABLE`] when they could not be read (`None`). With none missing it is
/// [`ALL_HELD`]. Else it is [`NOT_HELD`], the longest sorted prefix of whole handles,
/// comma-space separated, that fits [`MAX_FACT_VALUE_BYTES`], then `; {count} more` when handles
/// are left out, then `.` and ` Coverage digest: {hash}.` over every missing handle.
pub fn fact_value(missing: Option<&[String]>) -> String {
    let Some(missing) = missing else {
        return UNREADABLE.to_string();
    };
    let mut handles: Vec<&String> = missing.iter().collect();
    handles.sort();
    handles.dedup();
    if handles.is_empty() {
        return ALL_HELD.to_string();
    }
    let sorted: Vec<String> = handles.iter().map(|h| (*h).clone()).collect();
    let digest = format!(" Coverage digest: {}.", coverage_digest(&sorted));
    let n = sorted.len();
    let fixed = NOT_HELD.len() + ".".len() + digest.len();
    let suffix = |left: usize| {
        if left == 0 {
            0
        } else {
            format!("; {left} more").len()
        }
    };
    // the longest prefix that fits, each length counted without building the text
    let mut keep = 0usize;
    let mut list = 0usize;
    for k in 0..=n {
        if k > 0 {
            list += sorted[k - 1].len() + if k > 1 { ", ".len() } else { 0 };
        }
        if fixed + list + suffix(n - k) <= MAX_FACT_VALUE_BYTES {
            keep = k;
        }
    }
    let mut out = String::with_capacity(MAX_FACT_VALUE_BYTES);
    out.push_str(NOT_HELD);
    out.push_str(&sorted[..keep].join(", "));
    if keep < n {
        out.push_str(&format!("; {} more", n - keep));
    }
    out.push('.');
    out.push_str(&digest);
    out
}

/// What the host gives the project for coverage: the delivery marks of its agent sessions and
/// its reader of the person layer. A project with neither held nothing and reads only a person
/// layer that is this project or missing.
#[derive(Clone, Default)]
pub struct InstructionEnv {
    pub sessions: Option<Arc<SessionRegistry>>,
    pub person: Option<Arc<dyn PersonHost>>,
}

impl crate::Rdy {
    /// Sets what the host gives a propose for its coverage fact ([`InstructionEnv`]).
    pub fn set_instruction_env(&mut self, env: InstructionEnv) {
        self.instruction_env = env;
    }
}

/// The fact value of proposal version record `p` proposed by `caller` on `st` (the project at
/// `root`), under `env`.
pub(crate) fn proposer_fact(
    st: &ReadState,
    root: &Path,
    env: &InstructionEnv,
    caller: &Caller,
    p: &Proposal,
) -> String {
    let Ok(input) = proposal_input(st, p) else {
        return fact_value(None);
    };
    let Some(sets) = Rulesets::read(st, root, env.person.as_deref(), caller) else {
        return fact_value(None);
    };
    let miss = missing(sets.covering(&input), env.sessions.as_deref(), caller);
    fact_value(Some(&miss))
}

/// The coverage of one agent call, taken as the call is admitted: its acts and the state it
/// started on.
pub struct CallCoverage {
    acts: BTreeSet<InstructionAct>,
    caller: Caller,
    before: Arc<ReadState>,
}

impl CallCoverage {
    /// The coverage of a call by session `session` with acts `acts` on `engine`: none for a
    /// human session, whose actions get no agent-coverage advice.
    pub fn begin(
        engine: &dyn Engine,
        session: &Session,
        acts: BTreeSet<InstructionAct>,
    ) -> Option<CallCoverage> {
        if session.is_human() {
            return None;
        }
        Some(CallCoverage {
            acts,
            caller: Caller {
                actor: session.actor.clone(),
                run: session.run.clone(),
            },
            before: engine.read(),
        })
    }
}

thread_local! {
    /// What the action running on this thread resolved, while [`resolving`] collects.
    static RESOLVED: std::cell::RefCell<Option<HashSet<Seen>>> =
        const { std::cell::RefCell::new(None) };
}

/// One thing an action resolved.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Seen {
    /// A block resolved in a scope: its pairs are read there after the action.
    Scoped(Scope, BlockId),
    /// One (type, area) pair of a stored version read alone ([`note_stored`]), which no scope
    /// may hold now: taken as it was resolved.
    Pair(String, String),
}

/// What one action resolved from the ids, keys and paths it was given: distinct blocks, each
/// with the scope it was resolved in, and the pairs of the stored versions it read alone. At
/// most [`MAX_PAIRS`] are kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved(Vec<Seen>);

impl Resolved {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Adds `items` to `all` while it holds fewer than [`MAX_PAIRS`].
fn add_bounded(all: &mut HashSet<Seen>, items: impl IntoIterator<Item = Seen>) {
    for b in items {
        if all.len() >= MAX_PAIRS {
            return;
        }
        all.insert(b);
    }
}

/// Restores the collection [`resolving`] replaced (none, or an outer one), also when the action
/// unwinds; a nested collection's blocks are the outer one's too.
struct Collecting {
    outer: Option<HashSet<Seen>>,
    done: bool,
}

impl Collecting {
    fn finish(&mut self) -> Vec<Seen> {
        self.done = true;
        let mine = RESOLVED.with(|r| r.replace(None)).unwrap_or_default();
        if let Some(mut outer) = self.outer.take() {
            add_bounded(&mut outer, mine.iter().cloned());
            RESOLVED.with(|r| r.replace(Some(outer)));
        }
        mine.into_iter().collect()
    }
}

impl Drop for Collecting {
    fn drop(&mut self) {
        if !self.done {
            self.finish();
        }
    }
}

/// Runs action `f` on this thread and gives the blocks it resolved ([`note_resolved`],
/// [`note_stored`]): what a call that writes no change addresses (a read, a context or an
/// intent), whatever its reply's shape. A part of the action run on another thread is collected
/// through a [`Carry`]. It records only; it reads nothing.
pub fn resolving<R>(f: impl FnOnce() -> R) -> (R, Resolved) {
    let outer = RESOLVED.with(|r| r.replace(Some(HashSet::new())));
    let mut guard = Collecting { outer, done: false };
    let out = f();
    (out, Resolved(guard.finish()))
}

/// Whether this thread collects now.
fn collecting() -> bool {
    RESOLVED.with(|r| r.borrow().is_some())
}

/// Records `seen` while [`resolving`] collects. A no-op otherwise.
fn note(seen: impl FnOnce() -> Vec<Seen>) {
    RESOLVED.with(|r| {
        if let Some(all) = r.borrow_mut().as_mut() {
            add_bounded(all, seen());
        }
    });
}

/// Records that the running action resolved block `id` in `scope`, while [`resolving`]
/// collects. A no-op otherwise.
pub(crate) fn note_resolved(scope: &Scope, id: &BlockId) {
    note(|| vec![Seen::Scoped(scope.clone(), id.clone())]);
}

/// Records that the running action read the stored version `block` alone, in its one-block tree
/// `tree` (a content pin, D-FP6Y1): its own type, and the areas that tree gives, as resolved,
/// whatever scope holds the block later. A no-op, building no tree, unless [`resolving`]
/// collects.
pub(crate) fn note_stored(st: &ReadState, block: &Block, tree: impl FnOnce() -> Materialized) {
    if !collecting() {
        return;
    }
    let mut pairs = BTreeSet::new();
    add_pairs(st, &tree(), block, &mut pairs);
    note(|| pairs.into_iter().map(|(t, a)| Seen::Pair(t, a)).collect());
}

/// The collection of an action that a thread hands to another to run, such as a daemon's
/// writer: the other thread collects into it ([`Carry::run`]), and the handing thread takes it
/// back into its own ([`Carry::land`]). Empty, and free, when the handing thread collects
/// nothing.
#[derive(Clone, Debug)]
pub struct Carry(Option<Arc<std::sync::Mutex<Vec<Seen>>>>);

impl Carry {
    /// A carry for an action this thread hands on.
    pub fn here() -> Carry {
        Carry(collecting().then(Default::default))
    }

    /// Runs `f` on the thread it was handed to, collecting what it resolves for the handing
    /// thread.
    pub fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        let Some(slot) = &self.0 else {
            return f();
        };
        let (out, got) = resolving(f);
        slot.lock().unwrap_or_else(|e| e.into_inner()).extend(got.0);
        out
    }

    /// Back on the handing thread: adds what the action resolved to this thread's collection.
    pub fn land(self) {
        if let Some(slot) = self.0 {
            let got = std::mem::take(&mut *slot.lock().unwrap_or_else(|e| e.into_inner()));
            note(|| got);
        }
    }
}

/// What a call's result addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Addressed {
    /// Nothing: the call has no type or area pairs.
    Nothing,
    /// The changes it wrote.
    Changes(Vec<Hash>),
    /// The proposal version it wrote.
    Proposal(Hash),
    /// The blocks it resolved, when it wrote neither.
    Blocks(Resolved),
}

impl Addressed {
    /// What the result `out` of a call addresses: a proposal's `id` when `proposal`, else the
    /// `change` and `changes` it names; when it names none, the blocks the action resolved.
    pub fn of(out: &Value, proposal: bool, resolved: Resolved) -> Addressed {
        match Addressed::written(out, proposal) {
            Addressed::Nothing if !resolved.is_empty() => Addressed::Blocks(resolved),
            written => written,
        }
    }

    /// The changes or the proposal version `out` names.
    fn written(out: &Value, proposal: bool) -> Addressed {
        let hash = |v: &Value| v.as_str().and_then(|s| s.parse::<Hash>().ok());
        if proposal {
            return out
                .get("id")
                .and_then(hash)
                .map_or(Addressed::Nothing, Addressed::Proposal);
        }
        let mut changes: Vec<Hash> = out.get("change").and_then(hash).into_iter().collect();
        changes.extend(
            out.get("changes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(hash),
        );
        changes.sort();
        changes.dedup();
        if changes.is_empty() {
            Addressed::Nothing
        } else {
            Addressed::Changes(changes)
        }
    }
}

/// The warnings a call owes: its caller's missing covering rulesets, sorted.
pub struct Due {
    registry: Arc<SessionRegistry>,
    caller: Caller,
    missing: Vec<String>,
}

impl Due {
    /// The rows the reply carries now ([`advisory`]); the warnings it carries are marked sent.
    pub fn rows(&self) -> Vec<Value> {
        advisory(&self.registry, &self.caller, &self.missing)
    }

    pub fn missing(&self) -> &[String] {
        &self.missing
    }
}

/// The coverage of an admitted call after its action: its acts and what its result addressed
/// against the covering rulesets of `engine`'s project, compared with what the caller held. Each
/// missing ruleset is counted once ([`count_not_loaded`]) through `serving`, and the warnings are
/// returned to ride on the reply. None when nothing covers the call, when the project keeps no
/// session marks, or when the rulesets cannot be read (no advice is then given).
pub fn after_call(
    engine: &dyn Engine,
    call: CallCoverage,
    addressed: &Addressed,
    serving: Option<&Recorder>,
) -> Option<Due> {
    let registry = engine.instruction_sessions()?;
    let after = engine.read();
    let mut input = CoverageInput {
        acts: call.acts,
        blocks: vec![],
    };
    match addressed {
        Addressed::Nothing => {}
        Addressed::Changes(hashes) => {
            if let Ok(pairs) = change_pairs(&call.before, &after, hashes) {
                input.blocks = pairs;
            }
        }
        Addressed::Proposal(h) => {
            if let Ok(p) = after.reader().proposal(h)
                && let Ok(i) = proposal_input(&after, &p)
            {
                input.blocks = i.blocks;
                input.acts.extend(i.acts);
            }
        }
        Addressed::Blocks(resolved) => {
            input.blocks = resolved_pairs(&call.before, &after, resolved);
        }
    }
    if input.is_empty() {
        return None;
    }
    let host = engine.person_host();
    let sets = Rulesets::read(&after, &engine.root(), host.as_deref(), &call.caller)?;
    let miss = missing(sets.covering(&input), Some(&registry), &call.caller);
    if miss.is_empty() {
        return None;
    }
    let person = match (sets.person_meta(), host.as_deref()) {
        (Some(meta), Some(h)) => Some((meta, h)),
        _ => None,
    };
    count_not_loaded(&miss, &call.caller, serving, person);
    Some(Due {
        registry,
        caller: call.caller,
        missing: miss,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r6206_acts_follow_the_selector_order() {
        for (i, a) in InstructionAct::ALL.iter().enumerate() {
            assert_eq!(a.word(), ACTS[i]);
            assert_eq!(InstructionAct::parse(ACTS[i]), Some(*a));
        }
        assert_eq!(InstructionAct::parse("all"), None);
    }

    #[test]
    fn r6206_resolving_collects_one_action_and_restores_the_thread() {
        let id = |s: &str| BlockId::parse(s).unwrap();
        // outside a collection nothing is kept
        note_resolved(&Scope::Canon, &id("c-AAAA1"));
        let (((), inner), outer) = resolving(|| {
            note_resolved(&Scope::Canon, &id("c-BBBB1"));
            resolving(|| note_resolved(&Scope::Inflight, &id("c-CCCC1")))
        });
        assert_eq!(inner.0, vec![Seen::Scoped(Scope::Inflight, id("c-CCCC1"))]);
        // a nested collection's blocks are the outer one's too
        let mut got = outer.0;
        got.sort_by_key(|s| format!("{s:?}"));
        assert_eq!(
            got,
            vec![
                Seen::Scoped(Scope::Canon, id("c-BBBB1")),
                Seen::Scoped(Scope::Inflight, id("c-CCCC1"))
            ]
        );
        // an unwinding action leaves no collection behind
        let unwound = std::panic::catch_unwind(|| {
            resolving(|| {
                note_resolved(&Scope::Canon, &id("c-DDDD1"));
                panic!("the action failed")
            })
        });
        assert!(unwound.is_err());
        RESOLVED.with(|r| assert!(r.borrow().is_none(), "the thread collects nothing now"));
    }

    #[test]
    fn r6206_carry_collects_what_another_thread_resolves() {
        let id = |s: &str| BlockId::parse(s).unwrap();
        // a thread that collects nothing hands on an empty carry, and the other thread then
        // collects nothing either
        let idle = Carry::here();
        assert!(idle.0.is_none());
        std::thread::scope(|t| {
            t.spawn(|| {
                idle.run(|| note_resolved(&Scope::Canon, &id("c-AAAA1")));
                RESOLVED.with(|r| assert!(r.borrow().is_none()));
            });
        });
        // what the other thread resolves lands in the handing thread's collection
        let ((), got) = resolving(|| {
            note_resolved(&Scope::Canon, &id("c-BBBB1"));
            let carry = Carry::here();
            std::thread::scope(|t| {
                t.spawn(|| carry.run(|| note_resolved(&Scope::Inflight, &id("c-CCCC1"))));
            });
            carry.land();
        });
        let mut got = got.0;
        got.sort_by_key(|s| format!("{s:?}"));
        assert_eq!(
            got,
            vec![
                Seen::Scoped(Scope::Canon, id("c-BBBB1")),
                Seen::Scoped(Scope::Inflight, id("c-CCCC1"))
            ]
        );
    }

    #[test]
    fn r6206_fact_value_fits_and_ends_with_the_digest() {
        assert_eq!(fact_value(None), UNREADABLE);
        assert_eq!(fact_value(Some(&[])), ALL_HELD);
        let one = vec!["project:d-AAAAA".to_string()];
        let v = fact_value(Some(&one));
        assert_eq!(
            v,
            format!(
                "Not held by the proposing session: project:d-AAAAA. Coverage digest: {}.",
                coverage_digest(&one)
            )
        );
        let many: Vec<String> = (0..1000).map(|i| format!("project:d-{i:05}")).collect();
        let v = fact_value(Some(&many));
        assert!(v.len() <= MAX_FACT_VALUE_BYTES, "{}", v.len());
        assert!(v.ends_with(&format!(" Coverage digest: {}.", coverage_digest(&many))));
        assert!(v.contains(" more."), "{v}");
    }
}
