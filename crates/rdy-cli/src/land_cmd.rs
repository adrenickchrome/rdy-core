use crate::brief_text;
use crate::conn::{Conn, Env, call, human_session, io_error};
use crate::output::{hash_short, new_keys_text, num, text};
use crate::plan_cmd::item_text;
use rdy_daemon::ErrorReply;
use rdy_engine::proposal_show::canonical_proposal_ref;
use rdy_engine::readiness::ProposalPolicy;
use rdy_engine::{E_BAD_INPUT, E_INTERNAL};
use rdy_model::Hash;
use serde_json::{Value, json};
use std::io::Write;

#[derive(clap::Args)]
pub(crate) struct ProposeArgs {
    #[arg(long)]
    title: String,
    /// The view to propose (default: the session's, `work` for the human).
    #[arg(long)]
    view: Option<String>,
    /// Your plain-words summary for the approver.
    #[arg(long)]
    summary: Option<String>,
    /// The alternative set (as-<id>) the view is a member of; goes with --chosen.
    #[arg(long)]
    alt: Option<String>,
    /// The view's own member of that set (its label); goes with --alt.
    #[arg(long)]
    chosen: Option<String>,
    /// The agent that relays the person's words: your own actor. The run comes from your session. Proposes the person's own view (one they own, or work) on their word.
    #[arg(long, value_name = "ACTOR", requires = "evidence")]
    relayed_by: Option<String>,
    /// The person's words, quoted. Requires --relayed-by.
    #[arg(long, requires = "relayed_by")]
    evidence: Option<String>,
    /// The question the person was asked.
    #[arg(long, requires = "relayed_by")]
    question: Option<String>,
    /// Where the person said it (default: cli).
    #[arg(long = "session", requires = "relayed_by")]
    session_ref: Option<String>,
}

#[derive(clap::Args)]
pub(crate) struct ApproveArgs {
    proposal: String,
    /// The agent that relays the person's words: your own actor. The run comes from your session. Records a relayed approval.
    #[arg(long, value_name = "ACTOR", requires = "evidence")]
    relayed_by: Option<String>,
    /// The human's words, quoted. Requires --relayed-by and the exact version.
    #[arg(long, requires = "relayed_by")]
    evidence: Option<String>,
    /// The question the human was asked.
    #[arg(long, requires = "relayed_by")]
    question: Option<String>,
    /// Where the human said it (default: cli).
    #[arg(long = "session", requires = "relayed_by")]
    session_ref: Option<String>,
    /// Refuse the approval when canon has moved since the version was proposed.
    #[arg(long)]
    strict: bool,
}

#[derive(clap::Args)]
pub(crate) struct LandArgs {
    /// The version to land: P-<id>@<n>, P-<id> (its latest version) or a version hash.
    proposal: String,
}

#[derive(clap::Args)]
pub(crate) struct TagArgs {
    version: String,
    #[arg(long)]
    landing: Option<String>,
    #[arg(short = 'm', long)]
    message: Option<String>,
    /// The agent that relays the person's words: your own actor. The run comes from your session. Records the person's tag, relayed.
    #[arg(long, value_name = "ACTOR", requires = "evidence")]
    relayed_by: Option<String>,
    /// The person's words, quoted. Requires --relayed-by.
    #[arg(long, requires = "relayed_by")]
    evidence: Option<String>,
    /// The question the person was asked.
    #[arg(long, requires = "relayed_by")]
    question: Option<String>,
    /// Where the person said it (default: cli).
    #[arg(long = "session", requires = "relayed_by")]
    session_ref: Option<String>,
}

pub(crate) fn propose(env: &Env, a: ProposeArgs) -> Result<(Value, String), ErrorReply> {
    let ProposeArgs {
        title,
        view,
        summary,
        alt,
        chosen,
        relayed_by,
        evidence,
        question,
        session_ref,
    } = a;
    let alternatives = match (alt, chosen) {
        (Some(set), Some(chosen)) => Some(json!({"set": set, "chosen": chosen})),
        (None, None) => None,
        _ => {
            return Err(ErrorReply::new(
                E_BAD_INPUT,
                "--alt and --chosen go together",
                "pass both: --alt <set> --chosen <member>, or neither",
            ));
        }
    };
    let v = call(
        env,
        "propose",
        json!({
            "title": title,
            "view": view,
            "summary": summary,
            "alternatives": alternatives,
            "relayed_by": relayed_by,
            "evidence": evidence,
            "question": question,
            "session_ref": session_ref,
        }),
    )?;
    let t = propose_text(&v);
    Ok((v, t))
}

/// The propose reply as text: the proposal line, its summary and alternative, the blocking
/// conflicts and the tensions, the consequences part (coverage included) with a `not worked
/// out:` line for each part rdy could not read, the new keys, the warnings, then its readiness
/// (O20): `ready`, the policy's verdict as the card's `Policy` fact (`policy: <value>`, O13), the
/// land command when the policy accepts the version, and last the approve command; or `not ready:
/// <n> issue(s)` and one line per issue, with no approve command.
fn propose_text(v: &Value) -> String {
    let pref = text(&v["ref"]);
    let mut t = format!("proposal {pref} ({} changes)", num(&v["changes"]));
    t.push_str(&relayed_by_text(v));
    if let Some(s) = v["summary"].as_str() {
        t.push_str(&format!("\nsummary: {s}"));
    }
    if let Some(member) = v["alternative"]["member"].as_str() {
        t.push_str(&format!(
            "\nchooses {member} of {}",
            text(&v["alternative"]["set"])
        ));
    }
    let blocking = v["blocking"].as_array().map_or(0, Vec::len);
    if blocking > 0 {
        t.push_str(&format!(
            "\nblocking: {blocking} conflict(s) on blocks this proposal writes"
        ));
    }
    let tensions = v["tensions"].as_array().map_or(&[][..], Vec::as_slice);
    if !tensions.is_empty() {
        let refusing: Vec<&str> = tensions
            .iter()
            .filter(|t| t["refuses"].as_bool() == Some(true))
            .map(|t| text(&t["id"]))
            .collect();
        t.push_str(&format!(
            "\ntensions: {} ({} would refuse the landing{})",
            tensions.len() as u64 + num(&v["tensions_omitted"]),
            refusing.len(),
            if refusing.is_empty() {
                String::new()
            } else {
                format!(": {}", refusing.join(", "))
            }
        ));
        // D-WMCFW: each open advised semantic tension not yet accepted (a dismissed one is not
        // advised), those past the cut, and how to accept the advice for the set shown
        let mut advised = false;
        for tn in tensions {
            let j = &tn["judged"];
            if let Some(advice) = j["advice"].as_str()
                && !j["accepted"].is_object()
                && tn["status"].as_str() == Some("open")
            {
                advised = true;
                t.push_str(&format!(
                    "\nadvised to block: {} by {}: {advice}",
                    text(&tn["id"]),
                    text(&j["actor"])
                ));
            }
        }
        let more = num(&v["advised_omitted"]);
        if more > 0 {
            advised = true;
            t.push_str(&format!(
                "\nand {more} more advised to block (rdy show {pref} lists them)"
            ));
        }
        if let Some(d) = v["advised_digest"].as_str()
            && advised
        {
            t.push_str(&format!(
                "\naccept the advice with: rdy resolve --accept {pref} --digest {d}"
            ));
        }
    }
    t.push_str(&brief_text::consequences_text(v));
    if let Some(value) = v["instruction_coverage"]["value"].as_str() {
        t.push_str(&format!("\nInstruction coverage: {value}"));
    }
    t.push_str(&plan_text(v));
    t.push_str(&new_keys_text(v));
    // D-2YCVK: the propose report warns (W_UNAPPLIED_DECISION), as approve prints its warnings
    t.push_str(&warning_lines(&v["warnings"]));
    // D-ME2HD (O20): a version that is not ready lists each issue and gets no approve command
    if v["ready"] == true {
        t.push_str("\nready");
        // O13 (D-ZWP7Q): the verdict the assessment stores, and how an agent lands what it accepts
        let policy: Option<ProposalPolicy> = serde_json::from_value(v["policy"].clone()).ok();
        if let Some(p) = &policy {
            if let Some(value) = p.fact_value() {
                t.push_str(&format!("\npolicy: {value}"));
            }
            if p.accepts() {
                t.push_str(&format!("\nland with: rdy land {pref}"));
            }
        }
        t.push_str(&format!("\napprove with: rdy approve {pref}"));
    } else {
        let issues = v["issues"].as_array().map_or(&[][..], Vec::as_slice);
        t.push_str(&format!("\nnot ready: {} issue(s)", issues.len()));
        for i in issues {
            t.push_str(&format!(
                "\n  {} {}: {} (fix: {})",
                text(&i["code"]),
                i["block"].as_str().unwrap_or("-"),
                text(&i["message"]),
                text(&i["fix"])
            ));
        }
    }
    t
}

/// The change plan part of a propose reply, as lines after a line break each: `change plan:
/// <open> open, <closed> closed, <deferred> deferred`, then each open item the reply supplies in
/// the plan read's item format. A reply with no `plan` field gives none.
fn plan_text(v: &Value) -> String {
    let plan = &v["plan"];
    if !plan.is_object() {
        return String::new();
    }
    let mut t = format!(
        "\nchange plan: {} open, {} closed, {} deferred",
        num(&plan["open"]),
        num(&plan["closed"]),
        num(&plan["deferred"])
    );
    for item in plan["items"].as_array().into_iter().flatten() {
        t.push('\n');
        t.push_str(&item_text(item));
    }
    t
}

/// `rdy approve`: the approval op, through `land_with` (no switch of its own skips the person).
/// A person approving, or an agent relaying a person, first reads the version the argument
/// names with the shared resolver (`show`, by [`canonical_proposal_ref`], so every spelling the
/// approval takes is read: a full hash, `P-<id>@<n>` with any version the resolver parses, or
/// `P-<id>`), with that version's removal card when it carries content removal (Task 8's card,
/// read for that version alone: D-CC90E, D-6B1W1). The card is shown whole, and flushed, before
/// the approval op runs, so a refused or interrupted approval has still shown it: as text on
/// stdout, or with `--json` as text on stderr (stdout holds one JSON value, and the error object
/// is stderr's last line), where the reply (`removal_card`), or the error when the approval is
/// refused, carries it too. A card that cannot be written or flushed stops the approval before
/// it runs (`E_IO`). The approval then names that exact version, so a version proposed after
/// the card was read moves it (`E_PROPOSAL_MOVED`) instead of landing unseen. An agent's own
/// approval is refused as before, without the read.
pub(crate) fn approve(
    env: &Env,
    a: ApproveArgs,
    as_json: bool,
) -> Result<(Value, String), ErrorReply> {
    let reads_card = human_session(env)? || a.relayed_by.is_some();
    let mut c = Conn::open(env)?;
    let out = approve_on(
        &mut |op, args| c.op(op, args),
        reads_card,
        a,
        as_json,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    c.close();
    out
}

/// Runs one op on the approval's session.
type OpFn<'a> = dyn FnMut(&str, Value) -> Result<Value, ErrorReply> + 'a;

/// The approval on one session: `op` runs an op; the card goes to `stdout`, or to `stderr` with
/// `as_json`. With `reads_card`, the version is read, its card shown and the version bound first
/// ([`approve`]); the text returned is the landing lines alone, after the card.
fn approve_on(
    op: &mut OpFn<'_>,
    reads_card: bool,
    a: ApproveArgs,
    as_json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<(Value, String), ErrorReply> {
    let ApproveArgs {
        proposal,
        relayed_by,
        evidence,
        question,
        session_ref,
        strict,
    } = a;
    let spelling = if reads_card {
        canonical_proposal_ref(&proposal)
    } else {
        None
    };
    let bound = match &spelling {
        Some(s) => bound_version(op, &proposal, s)?,
        None => None,
    };
    let card = bound.as_ref().and_then(|b| b.card.clone());
    if let Some(text) = card.as_ref().and_then(|c| c["card"].as_str()) {
        let shown = if as_json {
            show_card(stderr, text)
        } else {
            show_card(stdout, text)
        };
        shown.map_err(|e| {
            io_error(
                e,
                "the removal card could not be shown, so nothing was approved; run rdy approve again where its output can be read",
            )
        })?;
    }
    // a relay names the exact version it relays: an unversioned relay goes to the approval as
    // typed, which refuses it before anything is written
    let unversioned_relay = relayed_by.is_some()
        && spelling
            .as_deref()
            .is_some_and(|s| s.starts_with("P-") && !s.contains('@'));
    let sent = match &bound {
        Some(b) if !unversioned_relay => b.version.as_str(),
        _ => proposal.as_str(),
    };
    let args = json!({
        "proposal": sent,
        "relayed_by": relayed_by,
        "evidence": evidence,
        "question": question,
        "session_ref": session_ref,
        "strict": strict.then_some(true),
    });
    match op("approve", args) {
        Ok(mut v) => {
            let t = approve_text(&v);
            if let Some(card) = card {
                v["removal_card"] = card;
            }
            Ok((v, t))
        }
        Err(mut e) => {
            if let Some(card) = card {
                e.extra.insert("removal_card".into(), card);
            }
            Err(e)
        }
    }
}

/// Writes the removal card `text` and a blank line to `to`, and flushes it: the card is shown
/// whole before the approval runs, or the approval does not run.
fn show_card(to: &mut dyn Write, text: &str) -> std::io::Result<()> {
    to.write_all(format!("{text}\n\n").as_bytes())?;
    to.flush()
}

/// The version an approval binds: its full hash, and its removal card (`ref`, `card`,
/// `card_hash`, `removal`) when it carries one.
struct Bound {
    version: String,
    card: Option<Value>,
}

/// Reads the version `proposal` names (`show`, the shared resolver, by `spelling`: the
/// [`canonical_proposal_ref`] of `proposal`, which resolves to the same version) and its removal
/// card. A version whose card cannot be read is refused with that error: the approval never
/// runs without the card it must show.
///
/// None when the hash names no proposal version: `show` also reads a landing, and refuses a hash
/// that is neither. The approval then refuses it in its own words (dq7).
fn bound_version(
    op: &mut OpFn<'_>,
    proposal: &str,
    spelling: &str,
) -> Result<Option<Bound>, ErrorReply> {
    let v = match op("show", json!({"id": spelling})) {
        Err(e) if e.code == E_BAD_INPUT && spelling.parse::<Hash>().is_ok() => return Ok(None),
        other => other?,
    };
    if v.get("proposal").is_none() {
        return Ok(None);
    }
    let p = &v["proposal"];
    if let Some(e) = p.get("removal_card_error") {
        return Err(ErrorReply::new(
            text(&e["code"]),
            text(&e["message"]),
            text(&e["fix"]),
        ));
    }
    let version = text(&p["id"]);
    if version.parse::<Hash>().is_err() {
        return Err(ErrorReply::new(
            E_INTERNAL,
            format!("the show of {proposal} names no version hash"),
            "report this as a bug in rdy",
        ));
    }
    Ok(Some(Bound {
        version: version.to_string(),
        card: p.get("removal_card").cloned(),
    }))
}

/// `rdy land` (D-ZWP7Q, O14): an agent session lands a version the authority policy accepts,
/// through the daemon's `land` op. The text is the approval's, with the assurance.
pub(crate) fn land(env: &Env, a: LandArgs) -> Result<(Value, String), ErrorReply> {
    let v = call(env, "land", json!({"proposal": a.proposal}))?;
    let t = land_text(&v);
    Ok((v, t))
}

/// The landing lines of `rdy land`: [`approve_text`]'s, with `assurance <assurance>` after the
/// landing line.
fn land_text(v: &Value) -> String {
    landing_text(v, true)
}

/// The landing lines of an approval, from its reply: the proposal, its summary, the landing,
/// the relay, the chosen alternative, the consequences, the rebases, new keys and warnings.
pub(crate) fn approve_text(v: &Value) -> String {
    landing_text(v, false)
}

/// [`approve_text`], with the `assurance` line after the landing when `assurance` is set.
fn landing_text(v: &Value, assurance: bool) -> String {
    let approved = text(&v["approved"]);
    let mut t = format!(
        "approving {approved}: {} ({} change(s))",
        text(&v["title"]),
        num(&v["changes"]),
    );
    if let Some(s) = v["summary"].as_str() {
        t.push_str(&format!("\nsummary: {s}"));
    }
    t.push_str(&format!(
        "\nlanded {} ({approved})",
        hash_short(text(&v["landing"]))
    ));
    t.push_str(&relayed_by_text(v));
    if assurance {
        t.push_str(&format!("\nassurance {}", text(&v["assurance"])));
    }
    if let Some(member) = v["chosen"]["member"].as_str() {
        t.push_str(&format!(
            "\nchose {member} of {}",
            text(&v["chosen"]["set"])
        ));
        let closed: Vec<&str> = v["closed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !closed.is_empty() {
            t.push_str(&format!("; closed {}", closed.join(", ")));
        }
    }
    t.push_str(&brief_text::consequences_text(v));
    for r in v["rebased"].as_array().into_iter().flatten() {
        if num(&r["conflicts"]) > 0 {
            t.push_str(&format!(
                "\nrebased {}: {} conflict(s)",
                text(&r["view"]),
                num(&r["conflicts"])
            ));
        }
    }
    t.push_str(&new_keys_text(v));
    t.push_str(&warning_lines(&v["warnings"]));
    t
}

/// One `warning <code>: <message>` line for each warning. A rule warning (`W_RULE_CHECK`, ck9,
/// D-JQD5X) carries text its pack's author wrote: it goes through the briefing's one-line
/// sanitizer, and its fix follows on a line of its own as `  fix: <fix>`.
fn warning_lines(warnings: &Value) -> String {
    let mut t = String::new();
    for w in warnings.as_array().into_iter().flatten() {
        if text(&w["code"]) == "W_RULE_CHECK" {
            t.push_str(&format!(
                "\nwarning {}: {}\n  fix: {}",
                text(&w["code"]),
                brief_text::one_line(text(&w["message"])),
                brief_text::one_line(text(&w["fix"]))
            ));
        } else {
            t.push_str(&format!(
                "\nwarning {}: {}",
                text(&w["code"]),
                text(&w["message"])
            ));
        }
    }
    t
}

/// `, relayed by <actor> (run <run>)`, or without the run clause when there is none: the
/// relayer as recorded (the session's actor and run; the flag names the actor alone); empty when
/// the reply names none.
fn relayed_by_text(v: &Value) -> String {
    match v["relayed_by"]["actor"].as_str() {
        Some(by) => format!(
            ", relayed by {}",
            rdy_engine::identity::actor_run_text(by, v["relayed_by"]["run"].as_str())
        ),
        None => String::new(),
    }
}

pub(crate) fn tag(env: &Env, a: TagArgs) -> Result<(Value, String), ErrorReply> {
    let TagArgs {
        version,
        landing,
        message,
        relayed_by,
        evidence,
        question,
        session_ref,
    } = a;
    let v = call(
        env,
        "tag",
        json!({
            "version": version,
            "landing": landing,
            "message": message,
            "relayed_by": relayed_by,
            "evidence": evidence,
            "question": question,
            "session_ref": session_ref,
        }),
    )?;
    let t = format!(
        "version {} → landing {}{}",
        text(&v["name"]),
        hash_short(text(&v["landing"])),
        relayed_by_text(&v)
    );
    Ok((v, t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdy_engine::is_proposal_ref;
    use rdy_engine::pending::{
        APPROVE_REASON, CARD_MAX_TOKENS, Item, ItemKind, ItemOption, Recommended, RemovalCard,
        card_hash, render_checked,
    };
    use rdy_model::Hash;
    use rdy_model::redaction::ReasonClass;
    use std::collections::BTreeMap;

    /// O17: the propose renderer's plan section is `change plan: <open> open, <closed> closed,
    /// <deferred> deferred`, then each supplied item in the plan read's line format; a reply with
    /// no `plan` field has no section at all.
    #[test]
    fn cp11_propose_plan_formatter_has_exact_lines() {
        assert_eq!(plan_text(&json!({"ref": "P-1@1", "changes": 1})), "");
        assert_eq!(plan_text(&json!({"plan": null})), "");
        let v = json!({"plan": {
            "open": 2, "closed": 1, "deferred": 3, "by_kind": {}, "code": 0,
            "items": [
                {"id": "pi-00000000000000aa", "kind": "update", "subject": "c-BBBBB",
                    "cause": "c-AAAAA", "edge": "references", "state": "open"},
                {"id": "pi-00000000000000bb", "kind": "confirm", "subject": "c-CCCCC",
                    "cause": "c-AAAAA", "edge": "references", "state": "open"}],
        }});
        assert_eq!(
            plan_text(&v),
            "\nchange plan: 2 open, 1 closed, 3 deferred\n\
pi-00000000000000aa update c-BBBBB: open (c-AAAAA)\n\
pi-00000000000000bb confirm c-CCCCC: open (c-AAAAA)"
        );
        let none = json!({"plan": {"open": 0, "closed": 4, "deferred": 0, "items": []}});
        assert_eq!(
            plan_text(&none),
            "\nchange plan: 0 open, 4 closed, 0 deferred"
        );
        // it sits after the consequences and before the approve line
        let mut reply = json!({"ref": "P-1@1", "changes": 1, "consequences": [],
            "ready": true, "issues": [], "policy": {"block": null, "version": null, "verdict": "needs_person", "rule": null, "role": null, "reasons": ["no authority policy is set"]}});
        reply["plan"] = none["plan"].clone();
        let t = propose_text(&reply);
        assert!(
            t.ends_with(
                "\nchange plan: 0 open, 4 closed, 0 deferred\nready\npolicy: needs a person: no authority policy is set\napprove with: rdy approve P-1@1"
            ),
            "{t}"
        );
    }

    /// What a person reads on stdout for reply `v`: the removal card shown before the approval, when
    /// there is one, then the landing lines ([`approve_text`]).
    fn approve_text_with(v: &Value, card: Option<&Value>) -> String {
        let lines = approve_text(v);
        match card.and_then(|c| c["card"].as_str()) {
            Some(card) => format!("{card}\n\n{lines}"),
            None => lines,
        }
    }

    /// The queue's approve item of a version that carries one secret removal request, with its
    /// card rendered whole and its digest, as the `pending` op serializes it.
    fn removal_item() -> (Item, Value) {
        let report = Hash([7; 32]);
        let mut item = Item {
            r#ref: "P-0123456789ab@1".into(),
            kind: ItemKind::Approve,
            title: "Remove the code".into(),
            why: "ready to land: 1 changes".into(),
            blocking: false,
            summary: Some("Removes the leaked code.".into()),
            summary_by: Some("agent:a".into()),
            facts: vec![],
            members: vec![],
            options: vec![ItemOption {
                id: "approve".into(),
                label: "Approve P-0123456789ab@1".into(),
                consequences: vec![
                    "Lands the proposal in canon.".into(),
                    "Approved content removal cannot be undone.".into(),
                ],
                recommended: Some(Recommended::new(APPROVE_REASON)),
            }],
            raised_by: "agent:a".into(),
            raised_at: "2026-10-17T00:00:00Z".into(),
            age: "today".into(),
            batch: None,
            exception: None,
            card: String::new(),
            card_hash: String::new(),
            removal: Some(vec![RemovalCard {
                request: Hash([9; 32]),
                report,
                versions: 2,
                blobs: 0,
                shared_blobs: 0,
                payloads: 3,
                bytes: 640,
                reason_class: ReasonClass::Secret,
                reason: "a leaked code".into(),
            }]),
            removal_reports: BTreeMap::from([(report, vec![])]),
            plan_binding: None,
            check_verdicts: vec![],
            exceptions: None,
            base_status: None,
            answered: None,
            assessment_binding: None,
        };
        item.card = render_checked(&item, CARD_MAX_TOKENS).unwrap();
        item.card_hash = card_hash(&item).to_string();
        let v = serde_json::to_value(&item).unwrap();
        (item, v)
    }

    /// rdx13 (D-CC90E, Task 8): a person's direct `rdy approve` of a version that carries a
    /// removal request prints that version's whole removal card, every mandatory line, before
    /// the landing lines; an ordinary approval prints what it always printed.
    #[test]
    fn rdx13_direct_approval_text_displays_the_complete_card() {
        let (item, v) = removal_item();
        let reply = json!({
            "approved": "P-0123456789ab@1", "title": "Remove the code", "changes": 1,
            "landing": "ab".repeat(32)
        });
        let plain = approve_text(&reply);
        assert_eq!(approve_text_with(&reply, None), plain);
        let t = approve_text_with(&reply, Some(&v));
        assert_eq!(t, format!("{}\n\n{plain}", item.card));
        let request = "09".repeat(32);
        let report = "07".repeat(32);
        for line in [
            "Content removal".to_string(),
            format!("  Request: {request}"),
            format!("  Report: {report}"),
            "  Versions: 2; blobs: 0; shared blobs: 0.".to_string(),
            "  Payloads: 3; bytes: 640.".to_string(),
            "  Reason class: secret.".to_string(),
            "  Reason: a leaked code".to_string(),
            format!("  {}", rdy_engine::W_REDACTION_COPIES_MESSAGE),
            format!("  {}", rdy_engine::W_REDACTION_QUOTES_MESSAGE),
            format!("  {}", rdy_engine::W_REDACTION_REUSE_MESSAGE),
            format!("  {}", rdy_engine::W_REDACTION_SECRET_MESSAGE),
            "Approved content removal cannot be undone.".to_string(),
        ] {
            assert!(
                t.lines().any(|l| l.trim_end() == line || l.contains(&line)),
                "{line}\n---\n{t}"
            );
        }
        assert!(t.ends_with("approving P-0123456789ab@1: Remove the code (1 change(s))\nlanded abababababab (P-0123456789ab@1)"), "{t}");
    }

    /// `rdy approve <proposal>` args for a person.
    fn args(proposal: &str, strict: bool) -> ApproveArgs {
        ApproveArgs {
            proposal: proposal.into(),
            relayed_by: None,
            evidence: None,
            question: None,
            session_ref: None,
            strict,
        }
    }

    /// A stream that records what was written to it, and what of that had been flushed at its
    /// last flush. `fail_write` or `fail_flush` makes its writes or its flushes fail, as a pipe
    /// whose reader is closed does.
    #[derive(Clone, Default)]
    struct Sink {
        written: std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
        flushed: std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
        fail_write: bool,
        fail_flush: bool,
    }

    impl Sink {
        fn failing(fail_write: bool, fail_flush: bool) -> Sink {
            Sink {
                fail_write,
                fail_flush,
                ..Sink::default()
            }
        }
        fn written(&self) -> String {
            String::from_utf8(self.written.borrow().clone()).unwrap()
        }
        fn flushed(&self) -> String {
            String::from_utf8(self.flushed.borrow().clone()).unwrap()
        }
    }

    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.fail_write {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.written.borrow_mut().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            *self.flushed.borrow_mut() = self.written.borrow().clone();
            Ok(())
        }
    }

    /// The show of version `version` carrying `item`'s removal card, and that card as the show
    /// carries it (`{ref, card, card_hash, removal}`).
    fn show_with_card(item: &Item, v: &Value, version: &str) -> (Value, Value) {
        let card = json!({
            "ref": item.r#ref, "card": item.card, "card_hash": item.card_hash,
            "removal": v["removal"],
        });
        let show = json!({"proposal": {
            "ref": item.r#ref, "id": version, "state": "open", "removal_card": card,
        }});
        (show, card)
    }

    /// The streams at the moment the approval op ran: stdout written, stdout flushed, stderr
    /// written, stderr flushed.
    type AtApproval = (String, String, String, String);

    /// rdx13 fix round 1 (findings 2 and 4), with the streams of fix round 2: the whole removal
    /// card is shown, and flushed, before the approval op runs, and a refused approval keeps it
    /// (the error carries it as `removal_card`). The op here observes the streams at the moment it
    /// runs: the mutation boundary. The card is read for the named version alone: any other op
    /// (the queue) panics.
    #[test]
    fn rdx13_the_card_is_shown_before_the_approval_runs() {
        let (item, v) = removal_item();
        let version = "ab".repeat(32);
        let (show, shown_card) = show_with_card(&item, &v, &version);
        let mut at_approval: Option<(AtApproval, Value)> = None;
        let (out, err_out) = (Sink::default(), Sink::default());
        let err = approve_on(
            &mut |op, a| match op {
                "show" => Ok(show.clone()),
                "approve" => {
                    at_approval = Some((
                        (
                            out.written(),
                            out.flushed(),
                            err_out.written(),
                            err_out.flushed(),
                        ),
                        a,
                    ));
                    Err(ErrorReply::new(
                        "E_PROPOSAL_MOVED",
                        "canon moved",
                        "approve without --strict",
                    ))
                }
                other => panic!("unexpected op {other}"),
            },
            true,
            args("P-0123456789ab", true),
            false,
            &mut out.clone(),
            &mut err_out.clone(),
        )
        .unwrap_err();
        let (seen, sent) = at_approval.expect("the approval ran");
        let card_text = format!("{}\n\n", item.card);
        assert_eq!(
            seen,
            (
                card_text.clone(),
                card_text.clone(),
                String::new(),
                String::new()
            ),
            "the card was shown on stdout, and flushed, before the op"
        );
        assert_eq!(out.written(), card_text, "and nothing after it");
        assert_eq!(sent["proposal"], version.as_str(), "the exact version");
        assert_eq!(sent["strict"], true);
        assert_eq!(err.code, "E_PROPOSAL_MOVED");
        assert_eq!(err.extra.get("removal_card"), Some(&shown_card));
        // an approval that runs prints the landing lines after the card it showed
        let reply = json!({
            "approved": item.r#ref, "title": "Remove the code", "changes": 1,
            "landing": "cd".repeat(32)
        });
        let out = Sink::default();
        let (v2, t) = approve_on(
            &mut |op, _| match op {
                "show" => Ok(show.clone()),
                "approve" => Ok(reply.clone()),
                other => panic!("unexpected op {other}"),
            },
            true,
            args("P-0123456789ab@1", false),
            false,
            &mut out.clone(),
            &mut Sink::default(),
        )
        .unwrap();
        assert_eq!(t, approve_text(&reply));
        assert_eq!(
            format!("{}{t}", out.written()),
            approve_text_with(&reply, Some(&shown_card))
        );
        assert_eq!(v2["removal_card"], shown_card);
    }

    /// rdx13 fix round 2 (finding 2): with `--json`, stdout holds one JSON value and stderr's
    /// last line holds the error object, so the card is shown as text on stderr, whole and
    /// flushed, before the approval op runs: an approval interrupted after it was authorized has
    /// still shown the card. The reply, or the error, also carries it as `removal_card`.
    #[test]
    fn rdx13_json_mode_shows_the_card_before_the_approval_runs() {
        let (item, v) = removal_item();
        let version = "ab".repeat(32);
        let (show, shown_card) = show_with_card(&item, &v, &version);
        let card_text = format!("{}\n\n", item.card);
        let reply = json!({
            "approved": item.r#ref, "title": "Remove the code", "changes": 1,
            "landing": "cd".repeat(32)
        });
        for refused in [true, false] {
            let mut at_approval: Option<AtApproval> = None;
            let (out, err_out) = (Sink::default(), Sink::default());
            let res = approve_on(
                &mut |op, _| match op {
                    "show" => Ok(show.clone()),
                    "approve" => {
                        at_approval = Some((
                            out.written(),
                            out.flushed(),
                            err_out.written(),
                            err_out.flushed(),
                        ));
                        if refused {
                            Err(ErrorReply::new(
                                "E_PROPOSAL_MOVED",
                                "canon moved",
                                "approve without --strict",
                            ))
                        } else {
                            Ok(reply.clone())
                        }
                    }
                    other => panic!("unexpected op {other}"),
                },
                true,
                args("P-0123456789ab@1", refused),
                true,
                &mut out.clone(),
                &mut err_out.clone(),
            );
            assert_eq!(
                at_approval.expect("the approval ran"),
                (
                    String::new(),
                    String::new(),
                    card_text.clone(),
                    card_text.clone()
                ),
                "refused {refused}: the card on stderr, flushed, before the op; stdout untouched"
            );
            assert_eq!(
                out.written(),
                "",
                "refused {refused}: stdout stays one JSON value"
            );
            assert_eq!(err_out.written(), card_text, "refused {refused}");
            match res {
                Err(e) => {
                    assert!(refused, "{e:?}");
                    assert_eq!(e.code, "E_PROPOSAL_MOVED");
                    assert_eq!(e.extra.get("removal_card"), Some(&shown_card));
                }
                Ok((v2, _)) => {
                    assert!(!refused);
                    assert_eq!(v2["removal_card"], shown_card);
                }
            }
        }
    }

    /// rdx13 fix round 2 (finding 3): a card that cannot be shown (its write or its flush fails,
    /// as on a closed pipe) stops the approval before the op runs, in either mode, with the
    /// output error.
    #[test]
    fn rdx13_a_card_that_cannot_be_shown_stops_the_approval() {
        let (item, v) = removal_item();
        let version = "ab".repeat(32);
        let (show, _) = show_with_card(&item, &v, &version);
        for as_json in [false, true] {
            for (fail_write, fail_flush) in [(true, false), (false, true)] {
                let failing = Sink::failing(fail_write, fail_flush);
                let (mut out, mut err_out) = if as_json {
                    (Sink::default(), failing)
                } else {
                    (failing, Sink::default())
                };
                let e = approve_on(
                    &mut |op, _| match op {
                        "show" => Ok(show.clone()),
                        other => panic!("{other} ran though the card was not shown"),
                    },
                    true,
                    args("P-0123456789ab@1", false),
                    as_json,
                    &mut out,
                    &mut err_out,
                )
                .unwrap_err();
                let case = format!("json {as_json}, write fails {fail_write}");
                assert_eq!(e.code, "E_IO", "{case}: {e:?}");
                assert!(e.fix.contains("nothing was approved"), "{case}: {e:?}");
            }
        }
    }

    /// A new project in `dir` whose view `work` holds a doc with one prose block; returns the
    /// block's id.
    fn project_with_prose(dir: &std::path::Path) -> String {
        let mut r = rdy_engine::Rdy::init(dir, "rdy-standard").unwrap();
        let ops = rdy_engine::parse_ops(vec![
            json!({"op": "create", "type": "folder", "id": "$f", "fields": {"name": "design", "title": "Design"}}),
            json!({"op": "create", "type": "doc", "id": "$d", "parent": "$f", "fields": {"title": "Doc", "doc_type": "page"}}),
            json!({"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "The code is ZEBRA-7731."}),
        ])
        .unwrap();
        let w = r
            .write(
                &rdy_engine::Session::human("human:qa".into(), rdy_model::Role::Writer).unwrap(),
                rdy_engine::WriteRequest {
                    view: "work".into(),
                    ops,
                    justification: None,
                    message: String::new(),
                },
            )
            .unwrap();
        r.close().unwrap();
        w.created["$p"].clone()
    }

    /// rdx13 fix round 1 (finding 3): an approval is bound to the exact version whose card was
    /// shown. Another writer records a second request and proposes version 2 between the card's
    /// read and the approval: `rdy approve P-<id>` (no version) shows version 1's card, approves
    /// version 1 and is refused because it moved; nothing lands.
    #[test]
    fn rdx13_an_approval_binds_the_version_whose_card_was_shown() {
        let dir = tempfile::tempdir().unwrap();
        let id = project_with_prose(dir.path());
        let local = rdy_engine::engine::Local::open(dir.path()).unwrap();
        let session =
            rdy_engine::Session::human("human:qa".into(), rdy_model::Role::Writer).unwrap();
        let cwd = dir.path().to_path_buf();
        let cx = rdy_daemon::OpContext {
            engine: &local,
            session: &session,
            human: "human:qa",
            cwd: &cwd,
            agent: &rdy_engine::signing_crypto::UnavailableAgent,
        };
        let run = |op: &str, a: Value| rdy_daemon::dispatch(&cx, op, a).map_err(ErrorReply::from);
        let redact = |reason: &str| {
            run(
                "redact",
                json!({"targets": [id], "reason_class": "secret", "reason": reason}),
            )
            .unwrap()
        };
        let propose = || {
            run(
                "propose",
                json!({"title": "Remove", "view": "work", "summary": "Removes the code."}),
            )
            .unwrap()
        };
        redact("first");
        let p1 = propose();
        let stable = p1["ref"]
            .as_str()
            .unwrap()
            .split('@')
            .next()
            .unwrap()
            .to_string();
        use rdy_engine::engine::Engine as _;
        let landings = || local.read().log_page(None, None).unwrap().len();
        let before = landings();
        let shown = Sink::default();
        let mut moved = false;
        let err = approve_on(
            &mut |op, a| {
                let out = run(op, a);
                if op != "approve" && !moved {
                    // the other writer, between the card's read and the approval
                    moved = true;
                    redact("second");
                    let p2 = propose();
                    assert!(p2["ref"].as_str().unwrap().ends_with("@2"), "{p2}");
                }
                out
            },
            true,
            args(&stable, false),
            false,
            &mut shown.clone(),
            &mut Sink::default(),
        )
        .unwrap_err();
        assert_eq!(err.code, "E_PROPOSAL_MOVED", "{err:?}");
        let shown = shown.written();
        assert_eq!(
            shown.matches("  Request: ").count(),
            1,
            "version 1's card: {shown}"
        );
        assert!(shown.contains("  Reason: first"), "{shown}");
        assert!(!shown.contains("  Reason: second"), "{shown}");
        assert_eq!(err.extra["removal_card"]["ref"], p1["ref"], "{err:?}");
        assert_eq!(landings(), before, "nothing landed");
        local.close().unwrap();
    }

    /// rdx13 fix round 2 (finding 1): every spelling the approval's resolver takes reads the
    /// version's card first. `canonical_proposal_ref` accepts exactly the text the resolver reads
    /// as a proposal (whatever it refuses on its syntax alone, it refuses), its spelling resolves
    /// to what the text resolves to, and `show` routes it to the proposal. `P-<id>@+1` is one:
    /// the resolver parses the version as a `u32`. The approval then shows the card and binds the
    /// version; an unversioned relay shows it too, and goes to the approval as typed, which
    /// refuses it before anything is written.
    #[test]
    fn rdx13_every_spelling_the_resolver_takes_reads_its_card() {
        use rdy_engine::engine::Engine as _;
        use rdy_engine::proposal_show::canonical_proposal_ref;
        let dir = tempfile::tempdir().unwrap();
        let id = project_with_prose(dir.path());
        let local = rdy_engine::engine::Local::open(dir.path()).unwrap();
        let session =
            rdy_engine::Session::human("human:qa".into(), rdy_model::Role::Writer).unwrap();
        let cwd = dir.path().to_path_buf();
        let cx = rdy_daemon::OpContext {
            engine: &local,
            session: &session,
            human: "human:qa",
            cwd: &cwd,
            agent: &rdy_engine::signing_crypto::UnavailableAgent,
        };
        let run = |op: &str, a: Value| rdy_daemon::dispatch(&cx, op, a).map_err(ErrorReply::from);
        run(
            "redact",
            json!({"targets": [id], "reason_class": "secret", "reason": "a leak"}),
        )
        .unwrap();
        let p = run(
            "propose",
            json!({"title": "Remove", "view": "work", "summary": "Removes the code."}),
        )
        .unwrap();
        let hash = p["id"].as_str().unwrap().to_string();
        let stable = p["ref"].as_str().unwrap()[2..]
            .split('@')
            .next()
            .unwrap()
            .to_string();
        let st = local.read();
        let syntax_refused = |t: &str| matches!(st.proposal_show(t), Err(e) if e.message.ends_with("is not a proposal id"));
        let upper = stable.to_ascii_uppercase();
        let short = &stable[..4];
        for t in [
            hash.clone(),
            format!("P-{stable}"),
            format!("P-{stable}@1"),
            format!("P-{stable}@01"),
            format!("P-{stable}@+1"),
            format!("P-{upper}@+1"),
            format!("P-{short}@+1"),
            format!("P-{stable}@+0"),
            format!("P-{stable}@0"),
            format!("P-{stable}@2"),
            format!("P-{stable}@4294967295"),
            format!("P-{stable}@4294967296"),
            format!("P-{stable}@-1"),
            format!("P-{stable}@ 1"),
            format!("P-{stable}@1 "),
            format!("P-{stable}@"),
            format!("P-{stable}@+"),
            format!("P-{stable}@1@1"),
            format!("P-{}", &stable[..3]),
            format!("P-{}", "a".repeat(65)),
            format!("p-{stable}"),
            hash.to_ascii_uppercase(),
            format!("{hash}0"),
            "P-".to_string(),
            String::new(),
            "p-AAAAA".to_string(),
        ] {
            let canon = canonical_proposal_ref(&t);
            assert_eq!(canon.is_none(), syntax_refused(&t), "{t:?}: {canon:?}");
            let Some(canon) = canon else { continue };
            assert!(
                is_proposal_ref(&canon) || canon.parse::<Hash>().is_ok(),
                "{t:?}: show routes {canon:?} to the proposal"
            );
            let outcome = |t: &str| match st.proposal_show(t) {
                Ok(s) => Ok(s.id),
                Err(e) => Err((e.code.to_string(), e.message)),
            };
            assert_eq!(outcome(&canon), outcome(&t), "{t:?} and {canon:?}");
        }
        drop(st);
        // the approval of `P-<id>@+1` shows the card, then names the version's hash
        for (named, relayed, sent_as) in [
            (format!("P-{stable}@+1"), false, hash.clone()),
            (format!("P-{upper}@+1"), true, hash.clone()),
            (format!("P-{stable}"), true, format!("P-{stable}")),
        ] {
            let shown = Sink::default();
            let mut sent: Option<(String, Value)> = None;
            let mut a = args(&named, false);
            if relayed {
                a.relayed_by = Some("agent:relay".into());
                a.evidence = Some("yes, remove it".into());
            }
            let e = approve_on(
                &mut |op, a| {
                    if op == "approve" {
                        sent = Some((shown.flushed(), a));
                        return Err(ErrorReply::new("E_TEST", "stopped here", "none"));
                    }
                    run(op, a)
                },
                true,
                a,
                false,
                &mut shown.clone(),
                &mut Sink::default(),
            )
            .unwrap_err();
            assert_eq!(e.code, "E_TEST", "{named}: {e:?}");
            let (seen, sent) = sent.expect("the approval ran");
            assert!(seen.contains("Content removal"), "{named}: {seen}");
            assert!(seen.contains("  Reason: a leak"), "{named}: {seen}");
            assert_eq!(sent["proposal"], sent_as.as_str(), "{named}");
        }
        local.close().unwrap();
    }

    /// r64010: the propose text prints the `Instruction coverage` fact after the consequences
    /// and before the readiness lines, and prints nothing for it when the reply holds none.
    #[test]
    fn r64010_propose_text_prints_instruction_coverage() {
        let mut v = json!({
            "ref": "P-1@1", "changes": 1, "tensions": [], "ready": true, "issues": [],
            "policy": {"block": null, "version": null, "verdict": "needs_person", "rule": null, "role": null, "reasons": ["no authority policy is set"]}
        });
        assert!(!propose_text(&v).contains("Instruction coverage"));
        v["instruction_coverage"] = json!({"value": "2 of 3 selectors covered"});
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\nInstruction coverage: 2 of 3 selectors covered\nready\npolicy: needs a person: no authority policy is set\napprove with: rdy approve P-1@1"
        );
    }

    /// A propose reply that could not read its tensions or its coverage says so, as a write
    /// reply does (M2f-b), instead of printing nothing for them.
    #[test]
    fn cc16_propose_text_names_what_was_not_worked_out() {
        let v = json!({
            "ref": "P-1@1", "changes": 1, "tensions": [],
            "tensions_error": "E_IO: tensions busy",
            "coverage_error": "E_IO: tensions busy",
            "ready": true, "issues": [], "policy": {"block": null, "version": null, "verdict": "needs_person", "rule": null, "role": null, "reasons": ["no authority policy is set"]}
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\nnot worked out: the tensions (E_IO: tensions busy)\nnot worked out: the coverage change (E_IO: tensions busy)\nready\npolicy: needs a person: no authority policy is set\napprove with: rdy approve P-1@1"
        );
    }

    /// Final review I3 (D-2YCVK): the propose report a person reads names each warning, as
    /// `rdy approve` does, before the approve command; `W_UNAPPLIED_DECISION` among them.
    #[test]
    fn cc16_propose_text_prints_the_warnings() {
        let v = json!({
            "ref": "P-1@1", "changes": 1, "tensions": [],
            "warnings": [{"severity": "warning", "code": "W_UNAPPLIED_DECISION", "block": "d-1",
                "message": "decision d-1 lands with no content that applies it",
                "fix": "link the content that carries it with decided_by"}],
            "ready": true, "issues": [], "policy": {"block": null, "version": null, "verdict": "needs_person", "rule": null, "role": null, "reasons": ["no authority policy is set"]}
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\nwarning W_UNAPPLIED_DECISION: decision d-1 lands with no content that applies it\nready\npolicy: needs a person: no authority policy is set\napprove with: rdy approve P-1@1"
        );
    }

    /// ck9 (D-JQD5X): a rule warning prints its fix on the next line, through the one-line
    /// sanitizer, in the propose and the approve text; every other warning prints as before.
    #[test]
    fn ck9_rule_warnings_print_their_fix_on_the_next_line() {
        let rule = json!({"severity": "warning", "code": "W_RULE_CHECK", "block": "c-1",
            "message": "rule owned fails on c-1: no\u{1b}[31m owner", "fix": "name\nan owner"});
        let other = json!({"severity": "warning", "code": "W_UNAPPLIED_DECISION", "block": "d-1",
            "message": "decision d-1 lands with no content that applies it", "fix": "link it"});
        let v = json!({
            "ref": "P-1@1", "changes": 1, "tensions": [], "warnings": [rule.clone(), other.clone()],
            "ready": true, "issues": [], "policy": {"block": null, "version": null, "verdict": "needs_person", "rule": null, "role": null, "reasons": ["no authority policy is set"]}
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\nwarning W_RULE_CHECK: rule owned fails on c-1: no [31m owner\n  fix: name an owner\nwarning W_UNAPPLIED_DECISION: decision d-1 lands with no content that applies it\nready\npolicy: needs a person: no authority policy is set\napprove with: rdy approve P-1@1"
        );
        let landed = json!({
            "landing": "a".repeat(64), "approved": "P-1@1", "title": "T", "changes": 1,
            "warnings": [rule, other], "rebased": [], "signatures": []
        });
        assert!(
            approve_text(&landed).ends_with(
                "\nwarning W_RULE_CHECK: rule owned fails on c-1: no [31m owner\n  fix: name an owner\nwarning W_UNAPPLIED_DECISION: decision d-1 lands with no content that applies it"
            ),
            "{}",
            approve_text(&landed)
        );
    }

    /// ap11 (O14): `rdy land` prints the landing as `rdy approve` does, with the assurance line
    /// after the landing line; `rdy approve` prints none.
    #[test]
    fn ap11_land_text_prints_the_assurance_after_the_landing() {
        let v = json!({
            "landing": "a".repeat(64), "approved": "P-123456789abc@1", "version": "b".repeat(64),
            "title": "Typo", "summary": "Fixes a typo.", "changes": 1, "assurance": "policy",
            "warnings": [], "rebased": [], "signatures": []
        });
        let landed = format!("landed {} (P-123456789abc@1)", hash_short(&"a".repeat(64)));
        assert_eq!(
            land_text(&v),
            format!(
                "approving P-123456789abc@1: Typo (1 change(s))\nsummary: Fixes a typo.\n{landed}\nassurance policy"
            )
        );
        assert_eq!(
            approve_text(&v),
            format!(
                "approving P-123456789abc@1: Typo (1 change(s))\nsummary: Fixes a typo.\n{landed}"
            )
        );
    }

    /// ap8 (D-ZWP7Q, O13): a ready version prints its verdict as the card's `Policy` fact after
    /// `ready`, and the land command before the approve command when the policy accepts it.
    #[test]
    fn ap8_propose_text_prints_the_policy_and_land_with() {
        let hex = "ab".repeat(32);
        let v = json!({
            "ref": "P-1@1", "changes": 1, "tensions": [], "ready": true, "issues": [],
            "policy": {"block": "ap-AAAAA", "version": hex, "verdict": "accepts",
                "rule": "drafts", "role": null, "reasons": []}
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\nready\npolicy: ap-AAAAA@abababababab: accepts under rule drafts\nland with: rdy land P-1@1\napprove with: rdy approve P-1@1"
        );
        let v = json!({
            "ref": "P-1@1", "changes": 1, "tensions": [], "ready": true, "issues": [],
            "policy": {"block": "ap-AAAAA", "version": hex, "verdict": "needs_person",
                "rule": null, "role": "approvers",
                "reasons": ["rule drafts: it records decision d-BBBBB"]}
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\nready\npolicy: ap-AAAAA@abababababab: needs a person from approvers: rule drafts: it records decision d-BBBBB\napprove with: rdy approve P-1@1"
        );
        // a version that is not ready has no verdict and prints none
        let v = json!({
            "ref": "P-1@1", "changes": 1, "tensions": [], "ready": false, "policy": null,
            "issues": []
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\nnot ready: 0 issue(s)"
        );
    }

    /// D-WMCFW: the propose report names each advised semantic tension not yet accepted, and
    /// the command that accepts the advice; an accepted one is not named again.
    #[test]
    fn se8_propose_text_names_the_advice_and_how_to_accept_it() {
        let v = json!({
            "ref": "P-1@1", "changes": 1, "tensions_omitted": 2,
            "advised_digest": "0123456789ab", "advised_omitted": 2,
            "tensions": [
                {"id": "tn-aaaaaaaaaaaa", "refuses": false, "status": "open",
                    "judged": {"actor": "agent:r", "advice": "it contradicts the gate rule"}},
                {"id": "tn-bbbbbbbbbbbb", "refuses": true, "status": "open",
                    "judged": {"actor": "agent:s", "advice": "x", "accepted": {"actor": "human:qa"}}},
                {"id": "tn-cccccccccccc", "refuses": false, "status": "open", "judged": {"actor": "agent:r"}},
                {"id": "tn-dddddddddddd", "refuses": false, "status": "dismissed",
                    "judged": {"actor": "agent:r", "advice": "y"}}
            ],
            "ready": true, "issues": [], "policy": {"block": null, "version": null, "verdict": "needs_person", "rule": null, "role": null, "reasons": ["no authority policy is set"]}
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\ntensions: 6 (1 would refuse the landing: tn-bbbbbbbbbbbb)\nadvised to block: tn-aaaaaaaaaaaa by agent:r: it contradicts the gate rule\nand 2 more advised to block (rdy show P-1@1 lists them)\naccept the advice with: rdy resolve --accept P-1@1 --digest 0123456789ab\nready\npolicy: needs a person: no authority policy is set\napprove with: rdy approve P-1@1"
        );
        // FR1 finding 3: a dismissed tension is not advised, so nothing asks to accept it
        let v = json!({
            "ref": "P-1@1", "changes": 1,
            "tensions": [{"id": "tn-dddddddddddd", "refuses": false, "status": "dismissed",
                "judged": {"actor": "agent:r", "advice": "y"}}],
            "ready": true, "issues": [], "policy": {"block": null, "version": null, "verdict": "needs_person", "rule": null, "role": null, "reasons": ["no authority policy is set"]}
        });
        assert_eq!(
            propose_text(&v),
            "proposal P-1@1 (1 changes)\ntensions: 1 (0 would refuse the landing)\nready\npolicy: needs a person: no authority policy is set\napprove with: rdy approve P-1@1"
        );
    }
}
