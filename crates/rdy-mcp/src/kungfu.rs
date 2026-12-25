//! The kungfu check (FW-MH.kungfu, D-Y18E1, D-FPHWP): whether a call holds the caller's session
//! value of the ruleset that owns its tool. It warns and counts. It never changes what a call does.
//!
//! [`Check::of`] removes the value from a call's arguments once, as the call enters, and keeps only
//! a bounded copy of it. [`evaluate`] runs once per request, after the request's claim succeeds and
//! before the action: it derives the caller's current value, compares, counts a miss and decides
//! what the reply owes. [`finish`] adds that to the complete reply, after the action has used its
//! budget, and marks a warning as sent only when a reply carried it.
//!
//! `rdy_instructions` takes a list of values instead ([`SuppliedList`]), which its own parser
//! reads. [`reloaded`] attributes them to the complete rulesets a reply delivers (O10), counts the
//! misses where they belong, and marks the delivery for the caller's session.
use crate::params::{Kungfu, take_supplied};
use crate::tools::{McpState, W_KUNGFU, add_reminder, error_json};
use rdy_engine::RdyError;
use rdy_engine::answer::relay::{RelayInput, relayed};
use rdy_engine::instruction_coverage::{
    Addressed, CallCoverage, Due, InstructionAct, Resolved, after_call, tool_acts,
};
use rdy_engine::instructions::{Caller, Layer, PersonHost, REMINDER, REMINDER_KEY, Valued};
use rdy_engine::kungfu::{self as table, Owner};
use rdy_engine::kungfu_counts::{Case, MAX_OBSERVATIONS, Observation, Recorder};
use rdy_engine::kungfu_session::{SessionRegistry, SessionValues, builtin_text};
use rmcp::model::{JsonObject, Tool};
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The owner that a due reminder speaks for: while it is due, its calls carry that and no warning.
const BOOTSTRAP: &str = "bootstrap";

/// The tool whose `kungfu` is a list, read by its own parser.
pub(crate) const INSTRUCTIONS_TOOL: &str = "rdy_instructions";

/// The full help of the `kungfu` argument on a tool that a ruleset covers (D-EQ96Q). No help
/// holds a value.
pub const TOOL_ARGUMENT_HELP: &str =
    "The kungfu value of the ruleset that covers this tool, from rdy_instructions.";

/// The full help of the `kungfu` list of `rdy_instructions`.
pub const INSTRUCTIONS_ARGUMENT_HELP: &str =
    "The kungfu values you hold, one for each ruleset you loaded.";

/// Adds `kungfu` to the input schema of a registered tool (D-EQ96Q): an optional list of strings
/// on `rdy_instructions`, an optional string on every tool that a ruleset covers, and nothing on
/// `rdy_session`. Only the published schema changes: [`Check::of`] still takes any value, and the
/// parameter structs, which the parser and its refusals read, do not declare it.
pub(crate) fn declare(tool: &mut Tool) {
    let property = if tool.name == INSTRUCTIONS_TOOL {
        json!({"type": "array", "items": {"type": "string"}, "description": INSTRUCTIONS_ARGUMENT_HELP})
    } else if table::policy(&tool.name).is_some_and(|p| p.ruleset.is_some()) {
        json!({"type": "string", "description": TOOL_ARGUMENT_HELP})
    } else {
        return;
    };
    let schema = Arc::make_mut(&mut tool.input_schema);
    // a tool with no parameters of its own has no `properties`
    if let Value::Object(properties) = schema.entry("properties").or_insert_with(|| json!({})) {
        properties.insert("kungfu".into(), property);
    }
}

/// The most bytes the advisory adds to a reply's compact JSON body, with its key and separators.
pub const ADVISORY_BYTES: usize = 512;

/// The most values one `rdy_instructions` call may supply.
pub const MAX_SUPPLIED: usize = 1024;

/// The fix of a reload's warning.
pub const RELOAD_FIX: &str = "Read the ruleset below and keep its kungfu value.";

/// The `W_KUNGFU` warning of a miss on `owner`'s tool.
pub fn warning(owner: &Owner, case: Case) -> Value {
    let message = match case {
        Case::NotLoaded => "This call has no kungfu value: you have not loaded this ruleset.",
        Case::Lost => "This call has no kungfu value: you may have lost your instructions.",
        Case::Wrong => {
            "This call's kungfu value is not current: your instructions may be out of date."
        }
    };
    let ruleset = format!("rdy:{}", owner.name);
    let fix = if owner.name == BOOTSTRAP {
        "Call rdy_instructions and re-read it".to_string()
    } else {
        format!("Call rdy_instructions {{load: [\"{ruleset}\"]}} and re-read it before you go on.")
    };
    json!({"code": W_KUNGFU, "message": message, "fix": fix, "ruleset": ruleset})
}

/// The `W_KUNGFU` warning of an instructions reply that delivers `handle` again, with a value that
/// is not current (`Wrong`) or with none after an earlier load (`Lost`).
pub fn reload_warning(handle: &str, case: Case) -> Value {
    let message = match case {
        Case::Wrong => "This ruleset's kungfu value is not current.",
        Case::Lost | Case::NotLoaded => {
            "This ruleset's kungfu value is missing after an earlier load."
        }
    };
    json!({"code": W_KUNGFU, "message": message, "fix": RELOAD_FIX, "ruleset": handle})
}

/// The values a session server derives with: the serving project's secret, read once.
pub type Values = Arc<OnceLock<SessionValues>>;

/// The serving project's values for `st`: read from its secret on first use and kept. A secret
/// that cannot be read is the bounded secret `E_IO`, and nothing is kept, so a repair holds.
pub(crate) fn values(st: &McpState) -> Result<SessionValues, RdyError> {
    if let Some(v) = st.kungfu_values.get() {
        return Ok(v.clone());
    }
    let v = SessionValues::open(&st.engine.root().join(".rdy"))?;
    let _ = st.kungfu_values.set(v.clone());
    Ok(v)
}

/// What a request's scalar value was as it entered: absent, a string of a value's length (kept
/// for the comparison after the claim), or anything else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Supplied {
    Missing,
    Value(String),
    Other,
}

impl Supplied {
    /// The class of this value against `expected`.
    pub fn against(&self, expected: &str) -> Kungfu {
        match self {
            Supplied::Missing => Kungfu::Missing,
            Supplied::Value(s) if s.as_bytes() == expected.as_bytes() => Kungfu::Correct,
            _ => Kungfu::Wrong,
        }
    }
}

/// The values one `rdy_instructions` call supplies in its `kungfu` list. A list of at most
/// [`MAX_SUPPLIED`] values of the value form, duplicates collapsed, is `Valid`. Anything else (a
/// wrong type, a malformed element, a longer list) is `Invalid`: it keeps no element and counts as
/// a supplied value that matches no ruleset. It never refuses the call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SuppliedList {
    #[default]
    Absent,
    Valid(BTreeSet<String>),
    Invalid,
}

impl SuppliedList {
    fn holds(&self, value: &str) -> bool {
        matches!(self, SuppliedList::Valid(s) if s.contains(value))
    }
}

impl<'de> Deserialize<'de> for SuppliedList {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<SuppliedList, D::Error> {
        d.deserialize_any(Shape { list: true })
            .map(|s| s.into_list())
    }
}

/// What one visit found: a list's verdict, or one element's value of the value form.
enum Found {
    List(SuppliedList),
    Element(Option<String>),
}

impl Found {
    fn into_list(self) -> SuppliedList {
        match self {
            Found::List(l) => l,
            Found::Element(_) => SuppliedList::Invalid,
        }
    }
}

/// Visits any JSON value without failing: the top level of the list (`list`), or one element.
struct Shape {
    list: bool,
}

impl Shape {
    fn other(&self) -> Found {
        if self.list {
            Found::List(SuppliedList::Invalid)
        } else {
            Found::Element(None)
        }
    }
}

impl<'de> Deserialize<'de> for Found {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Found, D::Error> {
        d.deserialize_any(Shape { list: false })
    }
}

impl<'de> Visitor<'de> for Shape {
    type Value = Found;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_str<E: de::Error>(self, s: &str) -> Result<Found, E> {
        if self.list {
            return Ok(self.other());
        }
        Ok(Found::Element(table::is_value(s).then(|| s.to_string())))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Found, E> {
        Ok(self.other())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Found, E> {
        Ok(self.other())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Found, E> {
        Ok(self.other())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Found, E> {
        Ok(self.other())
    }
    fn visit_unit<E: de::Error>(self) -> Result<Found, E> {
        Ok(self.other())
    }
    fn visit_none<E: de::Error>(self) -> Result<Found, E> {
        Ok(self.other())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Found, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(self.other())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Found, A::Error> {
        if !self.list {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            return Ok(Found::Element(None));
        }
        let mut out = BTreeSet::new();
        let mut n = 0usize;
        while let Some(found) = seq.next_element::<Found>()? {
            n += 1;
            match found {
                Found::Element(Some(v)) if n <= MAX_SUPPLIED => {
                    out.insert(v);
                }
                _ => {
                    // the rest is consumed and kept nowhere
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    return Ok(Found::List(SuppliedList::Invalid));
                }
            }
        }
        Ok(Found::List(SuppliedList::Valid(out)))
    }
}

/// What a reply owes after a miss.
enum Advice {
    /// `W_KUNGFU`, marked as sent for `caller` when a complete reply carries it.
    Warn {
        registry: Arc<SessionRegistry>,
        caller: Caller,
        owner: &'static Owner,
        case: Case,
    },
    /// The due reminder, in place of the warning. It marks nothing.
    Remind,
}

/// One evaluation per request, however many claimed steps the request takes.
#[derive(Default)]
struct Latch {
    evaluated: bool,
    advice: Option<Advice>,
}

/// One request's value, as its call entered.
#[derive(Clone)]
pub(crate) struct Check {
    /// The tool's owner; `None` for an exempt or unknown tool.
    owner: Option<&'static Owner>,
    supplied: Supplied,
    latch: Arc<Mutex<Latch>>,
}

impl Check {
    /// Removes the value from `args`, for `tool`. `rdy_instructions` keeps its list for its own
    /// parser; it is exempt, so it has no scalar value here.
    pub(crate) fn of(tool: &str, args: &mut Option<JsonObject>) -> Check {
        let owner = table::policy(tool)
            .and_then(|p| p.ruleset)
            .and_then(|handle| handle.strip_prefix("rdy:"))
            .and_then(table::owner);
        let supplied = if tool == INSTRUCTIONS_TOOL {
            Supplied::Missing
        } else {
            args.as_mut().map_or(Supplied::Missing, take_supplied)
        };
        Check {
            owner,
            supplied,
            latch: Default::default(),
        }
    }

    fn latch(&self) -> std::sync::MutexGuard<'_, Latch> {
        self.latch.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The check of one request, under its claim: the state's session is the call's. A later step of
/// the same request does nothing. A correct value rearms the owner's warning and delivers nothing.
/// A miss counts, always; a failed count changes nothing. With no session marks or no readable
/// secret there is no current value: the call runs, and nothing is evaluated.
pub(crate) fn evaluate(st: &McpState, check: &Check) {
    let Some(session) = st.session.as_ref() else {
        return;
    };
    let Some(registry) = st.engine.instruction_sessions() else {
        return;
    };
    let caller = Caller {
        actor: session.actor.clone(),
        run: session.run.clone(),
    };
    let read = st
        .hub
        .claims()
        .instructions_read(&(caller.actor.clone(), caller.run.clone()));
    evaluate_for(
        &registry,
        || values(st).ok(),
        &caller,
        read,
        || st.kungfu_counts.clone(),
        check,
    );
}

/// [`evaluate`] for a caller that has no state: the session marks, the serving secret's values
/// (made only when the tool has an owner), the call's `caller`, whether the reminder is paid, and
/// the recorder of the project that owns the count, made only when a miss needs it.
pub(crate) fn evaluate_for(
    registry: &Arc<SessionRegistry>,
    values: impl FnOnce() -> Option<SessionValues>,
    caller: &Caller,
    read: bool,
    recorder: impl FnOnce() -> Option<Recorder>,
    check: &Check,
) {
    let Some(owner) = check.owner else {
        return;
    };
    let mut latch = check.latch();
    if std::mem::replace(&mut latch.evaluated, true) {
        return;
    }
    let (Some(values), Some(text)) = (values(), builtin_text(owner.name)) else {
        return;
    };
    let handle = format!("rdy:{}", owner.name);
    let case = match check.supplied.against(&values.value(caller, text)) {
        Kungfu::Correct => {
            registry.clear_warned(caller, &handle);
            return;
        }
        Kungfu::Wrong => Case::Wrong,
        Kungfu::Missing if registry.was_held(caller, &handle) => Case::Lost,
        Kungfu::Missing => Case::NotLoaded,
    };
    if let Some(recorder) = recorder() {
        recorder.record(&caller.actor, caller.run.as_deref(), owner.name, case);
    }
    latch.advice = if owner.name == BOOTSTRAP && !read {
        Some(Advice::Remind)
    } else {
        Some(Advice::Warn {
            registry: Arc::clone(registry),
            caller: caller.clone(),
            owner,
            case,
        })
    };
}

/// The complete reply `out`, with what the request owes: the value, or a refusal's JSON. The
/// action's result, code, fix and warnings stay as they are, and the advisory goes last. A reply
/// that is not an object cannot carry a warning: it stays as it is, the mark stays clear, and the
/// next object reply of that owner carries the warning.
pub(crate) fn finish(check: Option<&Check>, out: Result<Value, RdyError>) -> Result<Value, Value> {
    let advice = check.and_then(|c| c.latch().advice.take());
    match (advice, out) {
        (None, Ok(v)) => Ok(v),
        (None, Err(e)) => Err(error_json(&e)),
        (Some(Advice::Remind), Ok(mut v)) => {
            add_reminder(&mut v);
            Ok(v)
        }
        (Some(Advice::Remind), Err(e)) => {
            let mut v = error_json(&e);
            if let Some(m) = v.as_object_mut() {
                m.insert(REMINDER_KEY.into(), REMINDER.into());
            }
            Err(v)
        }
        (
            Some(Advice::Warn {
                registry,
                caller,
                owner,
                case,
            }),
            out,
        ) => {
            let handle = format!("rdy:{}", owner.name);
            match out {
                Ok(mut v) => {
                    if v.is_object() && registry.mark_warned(&caller, &handle) {
                        crate::claims::append_warning(&mut v, warning(owner, case));
                    }
                    Ok(v)
                }
                Err(mut e) => {
                    if registry.mark_warned(&caller, &handle) {
                        e.warnings
                            .get_or_insert_default()
                            .push(warning(owner, case));
                    }
                    Err(error_json(&e))
                }
            }
        }
    }
}

/// The tools whose relay parser can yield a relay over MCP, and where their quote is: at the
/// top level, or in `relay` (rdy_propose).
fn relay_input(tool: &str, args: &Option<JsonObject>) -> Option<RelayInput> {
    let args = args.as_ref()?;
    let src = match tool {
        "rdy_answer" | "rdy_tag" | "rdy_dispute" => args,
        "rdy_propose" => args.get("relay")?.as_object()?,
        _ => return None,
    };
    let text = |k: &str| src.get(k).and_then(Value::as_str).map(str::to_string);
    Some(RelayInput {
        relayed_by: None,
        evidence: Some(text("evidence")?),
        question: text("question"),
        session_ref: text("session_ref"),
        kind: None,
    })
}

/// The coverage check of one request (stage 1, D-DAXES, O5): its tool and the relay its
/// arguments ask for, read once as the call enters; the warnings it owes, kept from the action
/// to the complete reply. It advises and counts. It never changes what a call does.
#[derive(Clone)]
pub(crate) struct Coverage {
    tool: String,
    relay: Option<RelayInput>,
    due: Arc<Mutex<Option<Due>>>,
}

impl Coverage {
    /// The check of a call of `tool` with `args`. `rdy_session` and `rdy_instructions` keep
    /// their own claim and delivery behaviour and get none.
    pub(crate) fn of(tool: &str, args: &Option<JsonObject>) -> Option<Coverage> {
        if tool == INSTRUCTIONS_TOOL || tool == crate::claims::SESSION_TOOL {
            return None;
        }
        Some(Coverage {
            tool: tool.to_string(),
            relay: relay_input(tool, args),
            due: Default::default(),
        })
    }

    /// The call's acts: the tool's, and relay when the existing relay parser yields a relay for
    /// the session.
    fn acts(&self, st: &McpState, session: &rdy_engine::Session) -> BTreeSet<InstructionAct> {
        let mut acts = tool_acts(&self.tool);
        if let Some(input) = &self.relay
            && let Ok(person) = rdy_engine::human_actor_for_env(&st.engine.root())
            && matches!(relayed(session, &person, input, true), Ok((_, Some(_))))
        {
            acts.insert(InstructionAct::Relay);
        }
        acts
    }

    /// Taken under the call's claim, before the action: the session's acts and the state the
    /// action starts on. None for a human session or a call with no session.
    pub(crate) fn begin(&self, st: &McpState) -> Option<CallCoverage> {
        let session = st.session.as_ref()?;
        CallCoverage::begin(&*st.engine, session, self.acts(st, session))
    }

    /// After the action: what its result addressed, the covering rulesets the caller never
    /// held, their counts, and the warnings the reply owes. A refused action addresses nothing.
    pub(crate) fn after(
        &self,
        st: &McpState,
        call: CallCoverage,
        out: &Result<Value, RdyError>,
        resolved: Resolved,
    ) {
        let addressed = match out {
            Ok(v) => Addressed::of(v, self.tool == "rdy_propose", resolved),
            Err(_) => Addressed::Nothing,
        };
        let due = after_call(&*st.engine, call, &addressed, st.kungfu_counts.as_ref());
        *self.due.lock().unwrap_or_else(PoisonError::into_inner) = due;
    }

    /// The rows the complete reply `v` (an object, or a refusal's JSON) carries last.
    fn append(&self, v: &mut Value) {
        let due = self
            .due
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(due) = due else {
            return;
        };
        // a reply that is not an object cannot carry a warning: every warning stays due
        if !v.is_object() {
            return;
        }
        for row in due.rows() {
            crate::claims::append_warning(v, row);
        }
    }
}

/// [`finish`], then the coverage rows the request owes, after every other warning.
pub(crate) fn finish_with(
    check: Option<&Check>,
    coverage: Option<&Coverage>,
    out: Result<Value, RdyError>,
) -> Result<Value, Value> {
    let mut done = finish(check, out);
    if let Some(c) = coverage {
        match &mut done {
            Ok(v) | Err(v) => c.append(v),
        }
    }
    done
}

/// The case of each complete ruleset an instructions reply delivers, by O10: a supplied current
/// value is no miss; a supplied value that is the ruleset's last delivered one is `Wrong`; then,
/// when a supplied value matched no ruleset that this reply delivers and is not the last delivered
/// value of a ruleset the caller holds (or the list was invalid), every ruleset left is `Wrong`;
/// else a ruleset left that a complete reply delivered before is `Lost`, and one never
/// delivered counts nothing. One entry per `valued` ruleset, in its order.
pub(crate) fn classify(
    registry: Option<&SessionRegistry>,
    caller: &Caller,
    supplied: &SuppliedList,
    valued: &[Valued],
) -> Vec<Option<Case>> {
    let mut matched: BTreeSet<String> = BTreeSet::new();
    // `None`: not settled yet; `Some(case)`: settled, a current value as `Some(None)`
    let mut out: Vec<Option<Option<Case>>> = vec![None; valued.len()];
    for (i, v) in valued.iter().enumerate() {
        if supplied.holds(&v.value) {
            matched.insert(v.value.clone());
            out[i] = Some(None);
        }
    }
    for (i, v) in valued.iter().enumerate() {
        if out[i].is_some() {
            continue;
        }
        if let Some(last) = registry.and_then(|r| r.last_value(caller, &v.handle))
            && supplied.holds(&last)
        {
            matched.insert(last);
            out[i] = Some(Some(Case::Wrong));
        }
    }
    let delivered: BTreeSet<&str> = valued.iter().map(|v| v.handle.as_str()).collect();
    let unmatched = match supplied {
        SuppliedList::Absent => false,
        SuppliedList::Invalid => true,
        SuppliedList::Valid(s) => s.iter().any(|v| {
            !matched.contains(v) && !registry.is_some_and(|r| r.holds_value(caller, v, &delivered))
        }),
    };
    out.into_iter()
        .zip(valued)
        .map(|(c, v)| match c {
            Some(c) => c,
            None if unmatched => Some(Case::Wrong),
            None if registry.is_some_and(|r| r.was_held(caller, &v.handle)) => Some(Case::Lost),
            None => None,
        })
        .collect()
}

/// Where an instructions reply's misses are counted.
pub(crate) struct Counts<'a> {
    /// The serving project's recorder: built-in and project misses, and person ones when the
    /// serving project is the meta project.
    pub(crate) serving: Option<Recorder>,
    /// The meta project at its configured path, and the host that reaches it: person misses when
    /// the person layer is another project. They are counted there and nowhere else.
    pub(crate) person: Option<(&'a Path, &'a dyn PersonHost)>,
}

/// After a complete instructions reply `out` for `caller`: each delivered ruleset's miss is
/// counted where it belongs and warned in `out`, then every complete valued ruleset is marked
/// delivered with its value. A failed count changes nothing in `out`.
pub(crate) fn reloaded(
    registry: Option<&SessionRegistry>,
    caller: &Caller,
    supplied: &SuppliedList,
    valued: &[Valued],
    counts: Counts<'_>,
    out: &mut Value,
) {
    let cases = classify(registry, caller, supplied, valued);
    let mut person: Vec<Observation> = vec![];
    for (v, case) in valued.iter().zip(&cases) {
        let Some(case) = *case else {
            continue;
        };
        match (&v.layer, &counts.person) {
            (Layer::Person, Some(_)) => {
                if person.len() < MAX_OBSERVATIONS {
                    person.push(Observation {
                        ruleset: v.handle.clone(),
                        case,
                    });
                }
            }
            (Layer::Rdy, _) => {
                if let Some(r) = &counts.serving {
                    let name = v.handle.strip_prefix("rdy:").unwrap_or(&v.handle);
                    r.record(&caller.actor, caller.run.as_deref(), name, case);
                }
            }
            _ => {
                if let Some(r) = &counts.serving {
                    r.record(&caller.actor, caller.run.as_deref(), &v.handle, case);
                }
            }
        }
        crate::claims::append_warning(out, reload_warning(&v.handle, case));
    }
    if let (false, Some((meta, host))) = (person.is_empty(), counts.person) {
        // a failed person count returns the reply as it is
        let _ = host.record(meta, caller, &person);
    }
    if let Some(r) = registry {
        for v in valued {
            r.mark_delivered(caller, &v.handle, &v.value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Caller {
        Caller {
            actor: "agent:tut".into(),
            run: Some("r1".into()),
        }
    }

    fn valued(handle: &str, value: &str) -> Valued {
        Valued {
            handle: handle.into(),
            layer: Layer::Rdy,
            value: value.into(),
        }
    }

    fn list(values: &[&str]) -> SuppliedList {
        SuppliedList::Valid(values.iter().map(|v| v.to_string()).collect())
    }

    #[test]
    fn r6411_classify_ignores_a_held_undelivered_value() {
        let reg = SessionRegistry::new();
        reg.mark_delivered(&me(), "rdy:write", "kf-11111111");
        let reply = [
            valued("rdy:bootstrap", "kf-22222222"),
            valued("rdy:approvals", "kf-33333333"),
        ];
        let got = classify(
            Some(&reg),
            &me(),
            &list(&["kf-22222222", "kf-11111111"]),
            &reply,
        );
        assert_eq!(got, vec![None, None]);
    }

    #[test]
    fn r6411_wrong_value_still_warns() {
        let reg = SessionRegistry::new();
        reg.mark_delivered(&me(), "rdy:write", "kf-11111111");
        let other = Caller {
            actor: "agent:tut".into(),
            run: Some("r2".into()),
        };
        reg.mark_delivered(&other, "rdy:write", "kf-44444444");
        let reply = [
            valued("rdy:bootstrap", "kf-22222222"),
            valued("rdy:approvals", "kf-33333333"),
        ];
        let got = classify(
            Some(&reg),
            &me(),
            &list(&["kf-22222222", "kf-00000000"]),
            &reply,
        );
        assert_eq!(got, vec![None, Some(Case::Wrong)]);
        // the value delivered to another run
        let got = classify(
            Some(&reg),
            &me(),
            &list(&["kf-22222222", "kf-44444444"]),
            &reply,
        );
        assert_eq!(got, vec![None, Some(Case::Wrong)]);
        let got = classify(Some(&reg), &me(), &SuppliedList::Invalid, &reply);
        assert_eq!(got, vec![Some(Case::Wrong), Some(Case::Wrong)]);
    }

    #[test]
    fn r6411_a_delivered_rulesets_extra_old_value_still_warns() {
        let reg = SessionRegistry::new();
        reg.mark_delivered(&me(), "rdy:write", "kf-aaaaaaaa");
        let reply = [
            valued("rdy:write", "kf-bbbbbbbb"),
            valued("rdy:approvals", "kf-33333333"),
        ];
        let got = classify(
            Some(&reg),
            &me(),
            &list(&["kf-bbbbbbbb", "kf-aaaaaaaa"]),
            &reply,
        );
        assert_eq!(got, vec![None, Some(Case::Wrong)]);
    }
}
