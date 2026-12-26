//! The ctl ops: one function per op, each against `&dyn Engine`. Every read op takes one
//! snapshot (`engine.read()`) and reads only through it; none touches the writer. Every write
//! op parses and checks its role here, then runs its engine call as one `Engine::write`
//! closure on the writer. Relative paths in args resolve against the session's working
//! directory.
use rdy_engine::answer::relay::{RelayInput, RelayRefusal, relayed};
use rdy_engine::engine::Engine;
use rdy_engine::inbox::api::{InboxRequest, run_inbox};
use rdy_engine::signing_crypto::SigningAgent;
use rdy_engine::tensions::api::{TensionsRequest, run_resolve, run_tensions};
use rdy_engine::{
    E_BAD_INPUT, E_LIMIT, E_PERMISSION, RdyError, ReadState, Relay, Scope, Session, alt, intent,
    view_api,
};
use rdy_mcp::tools::MAX_TOKENS_LIMIT;
use rdy_model::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod brief;
mod clone;
mod diff;
mod dispute;
mod dump;
mod edit;
pub mod hook;
mod instructions;
mod intake;
mod land;
mod links;
mod plan;
mod policy;
mod project;
mod publication;
pub(crate) mod publish;
mod read;
mod redaction;
mod remote;
mod review;
mod rule;
mod search;
mod signing;
mod site;
mod site_url;
pub(crate) mod sync;
mod wc;

use brief::brief;
use clone::clone;
use diff::{diff, query};
use dispute::dispute;
use dump::dump;
use edit::{
    edit_block, keys_assign, new_doc, new_finding, new_folder, new_instruction, new_profile,
    new_source,
};
use instructions::instructions;
use intake::{answer, pending};
use land::{approve, land, propose, tag};
use links::{adopt_upstream, links, new_repo_link};
use plan::{plan, reaffirm, repin};
use policy::policy;
pub use project::{Cleaned, clean_quarantine, quarantine};
use project::{check, compact, fsck, reindex};
use publication::{publication_baseline, publication_check};
use read::{block, coverage, impact, log, ls, show, status, suspects, tags, trace};
use redaction::redact;
use remote::remote;
use review::review;
use rule::rule;
use search::search;
use signing::{key_bind, key_retire, key_revoke, key_show, sign};
use site::{EXPORT_SHAPE, export, import, render};
pub(crate) use site::{export_print, render_static};
use site_url::site_url;
pub use wc::wc_in_flight;
use wc::{wc_commit, wc_nonce, wc_put_blob, wc_view};

/// What an op runs against: the engine, the calling session, the project's human actor (the
/// one the session was classified against), the session's working directory and the calling
/// process's own signer.
pub struct OpContext<'a> {
    pub engine: &'a dyn Engine,
    pub session: &'a Session,
    /// The human actor: a relayed approval is recorded as this person's (D-HA7YZ).
    pub human: &'a str,
    pub cwd: &'a Path,
    /// The caller's SSH agent: through the daemon, the process at the other end of the
    /// request's connection; in a direct CLI run, that process's own. Reads never ask it.
    pub agent: &'a dyn SigningAgent,
}

/// Runs `f` with the context of a direct run (the CLI's `--no-daemon`): its signer is this
/// process's own agent ([`crate::signing_transport::direct_agent`]), never a key file.
pub fn with_direct_context<T>(
    engine: &dyn Engine,
    session: &Session,
    human: &str,
    cwd: &Path,
    f: impl FnOnce(&OpContext<'_>) -> T,
) -> T {
    let agent = crate::signing_transport::direct_agent();
    f(&OpContext {
        engine,
        session,
        human,
        cwd,
        agent: &*agent,
    })
}

/// Every ctl op, in the order the docs list them. `session` is answered by the connection
/// host.
pub const OPS: &[&str] = &[
    "session",
    "status",
    "show",
    "ls",
    "log",
    "impact",
    "trace",
    "suspects",
    "tags",
    "block",
    "brief",
    "instructions",
    "links",
    "search",
    "diff",
    "query",
    "render",
    "publication_check",
    "publication_baseline",
    "export",
    "dump",
    "clone",
    "redact",
    "check",
    "new_folder",
    "new_doc",
    "new_profile",
    "new_finding",
    "new_source",
    "new_instruction",
    "new_repo_link",
    "rule",
    "keys_assign",
    "edit_block",
    "adopt_upstream",
    "propose",
    "approve",
    "land",
    "dispute",
    "policy",
    "tag",
    "import",
    "reindex",
    "fsck",
    "compact",
    "view",
    "wc_view",
    "wc_commit",
    "wc_nonce",
    "intent",
    "alt",
    "tensions",
    "resolve",
    "review",
    "wc_put_blob",
    "coverage",
    "inbox",
    "site_url",
    "pending",
    "plan",
    "reaffirm",
    "repin",
    "answer",
    "sign",
    "key_show",
    "remote",
    "key_bind",
    "key_retire",
    "key_revoke",
    "publish",
    "hook",
    "push",
    "pull",
    "restore",
];

/// ain5: the ops whose successful replies carry the reminder while it is owed, the CLI's
/// overview (`status`) and its briefings (`brief`), as `rdy_overview` and `rdy_brief` carry it.
pub const REMINDER_OPS: &[&str] = &["status", "brief"];

/// Puts the reminder last on `out`, the reply of `op`, when `op` is one of [`REMINDER_OPS`] and
/// the reminder is `owed`. It is part of the reply only, never of a briefing's facts or token.
pub fn with_reminder(op: &str, out: &mut Value, owed: bool) {
    if owed
        && REMINDER_OPS.contains(&op)
        && let Some(m) = out.as_object_mut()
    {
        m.insert(
            rdy_engine::instructions::REMINDER_KEY.into(),
            Value::String(rdy_engine::instructions::REMINDER.into()),
        );
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

/// Why an agent session is refused a tag.
pub(crate) const AGENT_NOT_APPROVER: &str = "agent sessions cannot tag";

/// How the refusal is fixed.
pub(crate) const AGENT_NOT_APPROVER_FIX: &str =
    "tags are the person's acts: ask the person to run the command";

/// Why an agent session is refused an approval it does not relay.
const AGENT_NOT_RELAYING: &str = "an agent approves only by relaying a person's approval";

/// How that refusal is fixed.
const AGENT_NOT_RELAYING_FIX: &str = "ask the person, then pass --relayed-by <your actor> --evidence \"<their words>\" --question \"<what you asked>\"";

/// Why a human session is refused a relay (D-HA7YZ, Q2).
const HUMAN_RELAY: &str =
    "a person approves as themselves; only the relaying agent records a relay";

/// How that refusal is fixed.
const HUMAN_RELAY_FIX: &str = "if you are the person, drop the relay flags. If you relay for the person, set RDY_ACTOR=agent:<name> to your own actor and pass that actor in --relayed-by with the person's words in --evidence";

/// The session a tag runs as: a human session as an approver; an agent session
/// is refused with `E_PERMISSION`.
pub(crate) fn approver(s: &Session) -> Result<Session, RdyError> {
    if s.is_human() {
        Ok(Session {
            role: Role::Approver,
            ..s.clone()
        })
    } else {
        Err(RdyError::new(
            E_PERMISSION,
            AGENT_NOT_APPROVER,
            AGENT_NOT_APPROVER_FIX,
        ))
    }
}

/// The session an approval runs as, and the agent that relays it (D-HA7YZ). It runs the relay
/// table (`answer::relay::relayed`, at the command line: not implicit) and words its refusals
/// in the approval's own texts (O19):
/// - a human session with no relay flags: the human, as an approver; no relay;
/// - a human session with `relayed_by`: refused (`E_PERMISSION`); with evidence alone: refused
///   (`E_BAD_INPUT`, the pairing);
/// - an agent session with no `relayed_by`: refused (`E_PERMISSION`);
/// - an agent session with `relayed_by` but no evidence: refused (`E_BAD_INPUT`, the pairing);
///   with blank evidence, the landing's own refusal of an empty quote (`E_BAD_INPUT`);
/// - an agent session whose `relayed_by` is exactly its actor (the actor alone, D-PWB82): the
///   human actor (`cx.human`) as the approver, relayed by the session's actor and run (the run
///   taken from the session, never from the flag);
/// - an agent session whose `relayed_by` is outside the actor form: the grammar's refusal
///   (`E_BAD_INPUT`);
/// - an agent session whose `relayed_by` is another actor: refused (`E_PERMISSION`), with a fix
///   that names the session's actor, the spelling this check accepts;
/// - a human session with `session_ref` or `question` and no relay: refused (`E_BAD_INPUT`,
///   `<field> needs relayed_by`), `session_ref` named first;
/// - a quote or a question longer than the table allows, or a `session_ref` longer than a view
///   name: the table's refusal (`E_BAD_INPUT`).
///
/// The whole relay (`relayed_by`, `evidence`, `question`, `session_ref`) goes through the table.
/// The relayer it returns is the one the landing records.
pub(crate) fn relay_approver(
    cx: &OpContext,
    input: &RelayInput,
) -> Result<(Session, Option<Relay>), RdyError> {
    let s = cx.session;
    match relayed(s, cx.human, input, false) {
        // a human approves as the session's own actor, as before the table
        Ok((_, None)) => Ok((approver(s)?, None)),
        Ok((who, Some(relay))) => Ok((who, Some(relay))),
        Err(refusal) => Err(approval_refusal(s, input, refusal)),
    }
}

/// A refusal of the relay table in the approval's own texts and codes.
fn approval_refusal(s: &Session, input: &RelayInput, refusal: RelayRefusal) -> RdyError {
    let relayed_by = input.relayed_by.as_deref();
    let evidence = input.evidence.as_deref();
    let pair = || RdyError::new(E_BAD_INPUT, RELAY_PAIR, RELAY_PAIR_FIX);
    let not_relaying = || RdyError::new(E_PERMISSION, AGENT_NOT_RELAYING, AGENT_NOT_RELAYING_FIX);
    match refusal {
        RelayRefusal::HumanRelays if relayed_by.is_some() => {
            RdyError::new(E_PERMISSION, HUMAN_RELAY, HUMAN_RELAY_FIX)
        }
        RelayRefusal::HumanRelays => pair(),
        RelayRefusal::NoEvidence => match (relayed_by, evidence) {
            (None, _) => not_relaying(),
            (Some(_), None) => pair(),
            // the flag names the relayer before the quote is read
            (Some(by), Some(_)) => match not_itself(s, by) {
                Some(e) => e,
                None => RdyError::new(
                    E_BAD_INPUT,
                    "the evidence quote is empty",
                    "quote the human's words with --evidence",
                ),
            },
        },
        RelayRefusal::NoRelayedBy | RelayRefusal::RelayedByOverMcp => not_relaying(),
        RelayRefusal::NotItself { by, .. } => not_itself(s, &by).unwrap_or_else(pair),
        // a person's session_ref or question with no relay: named in the approval's order
        RelayRefusal::NeedsEvidence { .. } if relayed_by.is_none() && evidence.is_none() => {
            let field = if input.session_ref.is_some() {
                "session_ref"
            } else {
                "question"
            };
            RdyError::new(
                E_BAD_INPUT,
                format!("{field} needs relayed_by"),
                format!("pass relayed_by and evidence with it, or drop {field}"),
            )
        }
        RelayRefusal::NeedsEvidence { .. } => pair(),
        r @ (RelayRefusal::TooLong
        | RelayRefusal::SessionRefTooLong
        | RelayRefusal::BadIdentity { .. }) => r.error(),
    }
}

/// The refusal of a `relayed_by` that is not the session's actor, if it is not: the grammar's
/// refusal (`E_BAD_INPUT`) when it is outside the actor form, else `E_PERMISSION` when it is
/// another actor. The flag names an actor only (D-PWB82) and is compared whole, never split: an
/// agent actor may contain '/', and the run always comes from the session.
fn not_itself(s: &Session, by: &str) -> Option<RdyError> {
    if let Err(e) = rdy_engine::identity::validate_actor(by) {
        return Some(e);
    }
    (by != s.actor).then(|| {
        RdyError::new(
            E_PERMISSION,
            format!(
                "{} relays only as itself, not as {by}",
                rdy_engine::identity::actor_run_text(&s.actor, s.run.as_deref())
            ),
            format!(
                "pass --relayed-by {} with the person's words in --evidence",
                s.actor
            ),
        )
    })
}

/// Why half a relay is refused.
pub(crate) const RELAY_PAIR: &str = "relayed_by and evidence go together";

/// How that refusal is fixed.
pub(crate) const RELAY_PAIR_FIX: &str = "pass both (--relayed-by and --evidence) or neither";

/// The view a write op targets: `view` without a leading `view:`, else the session's default.
pub(crate) fn view_of(s: &Session, view: Option<String>) -> String {
    match view {
        Some(v) => v.strip_prefix("view:").map(String::from).unwrap_or(v),
        None => s.default_view(),
    }
}

/// Deserializes `args` as `T`; a failure is `E_BAD_INPUT` naming the op and its shape (an
/// unknown field by its path in `args`).
fn parse<T: serde::de::DeserializeOwned>(
    op: &str,
    args: Value,
    shape: &str,
) -> Result<T, RdyError> {
    let args = if args.is_null() { json!({}) } else { args };
    T::deserialize(&args).map_err(|e| {
        let msg = e.to_string();
        rdy_engine::did_you_mean::unknown_field_error_in(op, &msg, &args).unwrap_or_else(|| {
            RdyError::new(
                E_BAD_INPUT,
                format!("{op}: {msg}"),
                format!("args for {op}: {shape}"),
            )
        })
    })
}

fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("a reply serializes")
}

/// `p` as given when absolute, else under `cwd`. On Windows a path with a root and no drive
/// (`/x`) is on `cwd`'s drive; it is spelled with the native separator, never `C:/x`.
pub(crate) fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else if path.has_root() {
        cwd.join(path).components().collect()
    } else {
        cwd.join(path)
    }
}

/// The scope a read op names; reads default to canon, as the CLI does.
pub(crate) fn scope_of(
    st: &ReadState,
    s: &OpContext,
    text: Option<&str>,
) -> Result<Scope, RdyError> {
    match text {
        Some(t) => st.resolve_read_scope(t, Some(&s.session.default_view())),
        None => Ok(Scope::Canon),
    }
}

/// Runs the ctl op `op` with `args`. An unknown op is `E_BAD_INPUT` naming every op. The `hook`
/// op runs under its own [`hook::default_run`]; [`dispatch_with`] gives it the caller's.
///
/// Every op is a new response, so it first checks the state the engine serves now: a state
/// read before a content removal refuses with `E_REDACTED_STATE`, before any op parses or reads
/// (plan Redaction: one response-check layer, no name allowlist). The CLI's direct route calls
/// this function too. The acquired state marks where the response starts; an op may read a
/// newer one.
pub fn dispatch(cx: &OpContext, op: &str, args: Value) -> Result<Value, RdyError> {
    dispatch_with(cx, op, args, &hook::default_run())
}

/// [`dispatch`], with `run` as the `hook` op's run context: its deadline and cancellation
/// signal reach the shared check and its Git children (FW-HOOK). Every other op ignores it.
pub fn dispatch_with(
    cx: &OpContext,
    op: &str,
    args: Value,
    run: &rdy_engine::hooks::RunContext,
) -> Result<Value, RdyError> {
    let state = cx.engine.read();
    state.ensure_current_epoch()?;
    drop(state);
    match op {
        "session" => Err(RdyError::new(
            E_BAD_INPUT,
            "the session op is answered by the daemon connection, not by dispatch",
            "send it once, first, on a ctl connection",
        )),
        "status" => status(cx, parse(op, args, "{log_bytes?}")?),
        "show" => show(cx, parse(op, args, "{id, scope?, blame?}")?),
        "ls" => ls(cx, parse(op, args, "{path?, scope?, depth?}")?),
        "log" => log(cx, parse(op, args, "{limit?, since?, verify?}")?),
        "impact" => impact(cx, parse(op, args, "{id, depth?, scope?}")?),
        "trace" => trace(
            cx,
            parse(op, args, "{id, scope?, depth?, detail?, max_tokens?}")?,
        ),
        "suspects" => suspects(cx, parse(op, args, "{scope?}")?),
        "tags" => {
            parse::<NoArgs>(op, args, "{}")?;
            tags(cx)
        }
        "block" => block(cx, parse(op, args, "{id, view?}")?),
        "brief" => brief(
            cx,
            parse(
                op,
                args,
                "{ids?, path?, code_path?, page?, scope?, view?, max_tokens?}",
            )?,
        ),
        "search" => search(
            cx,
            parse(
                op,
                args,
                "{query?, like?, like_text?, regex?, ignore_case?, scope?, max_tokens?, page?, types?, traits?, path?, lifecycle?, changed_since?, exclude_history?, governed_by?, describes?, linked_to?, mentions?, suspect?, tension?, coverage_below?, sort?}",
            )?,
        ),
        "diff" => diff(cx, parse(op, args, "{from, to?, doc?, detail?}")?),
        "query" => query(cx, parse(op, args, "{filter?, query?, scope?}")?),
        "render" => render(cx, parse(op, args, "{out, scope?, profile?}")?),
        "publication_check" => publication_check(
            cx,
            parse(
                op,
                args,
                "{profile, scope?, against?, against_baseline?, release?}",
            )?,
        ),
        "publication_baseline" => {
            publication_baseline(cx, parse(op, args, "{profile, scope, out?}")?)
        }
        "export" => export(cx, parse(op, args, EXPORT_SHAPE)?),
        "dump" => dump(cx, parse(op, args, "{out, after?}")?),
        "clone" => clone(cx, parse(op, args, "{dir, fork?, url?, at?}")?),
        "redact" => redact(
            cx,
            parse(
                op,
                args,
                "{targets, reason_class, reason, dry_run?, view?, max_tokens?}",
            )?,
        ),
        "check" => check(cx, parse(op, args, "{path, pack?, wc?, view?}")?),
        "new_folder" => new_folder(cx, parse(op, args, "{path, view?}")?),
        "new_doc" => new_doc(cx, parse(op, args, "{path, view?, doc_type?, title?}")?),
        "new_profile" => new_profile(
            cx,
            parse(
                op,
                args,
                "{key, parent, title, audience, select, description?, trail?, view?}",
            )?,
        ),
        "new_finding" => new_finding(
            cx,
            parse(op, args, "{statement, evidence, parent?, view?}")?,
        ),
        "new_source" => new_source(
            cx,
            parse(op, args, "{title, kind, locator, version?, parent?, view?}")?,
        ),
        "new_instruction" => new_instruction(
            cx,
            parse(
                op,
                args,
                "{parent, text, applies_to, reason, locked?, view?}",
            )?,
        ),
        "new_repo_link" => new_repo_link(
            cx,
            parse(op, args, "{alias, parent, repo, profile, title?, view?}")?,
        ),
        "rule" => rule(cx, &args),
        "keys_assign" => keys_assign(cx, parse(op, args, "{view?}")?),
        "edit_block" => edit_block(
            cx,
            parse(
                op,
                args,
                "{yaml, view?, base?, conflict?, brief?, max_tokens?, reason?}",
            )?,
        ),
        "adopt_upstream" => adopt_upstream(cx, parse(op, args, "{old, adopted_as, view?}")?),
        "propose" => propose(
            cx,
            parse(
                op,
                args,
                "{title, view?, summary?, max_tokens?, alternatives?, relayed_by?, evidence?, question?, session_ref?, plan_answers?}",
            )?,
        ),
        "approve" => approve(
            cx,
            parse(
                op,
                args,
                "{proposal, relayed_by?, evidence?, question?, session_ref?, strict?}",
            )?,
        ),
        "land" => land(cx, parse(op, args, "{proposal}")?),
        "dispute" => dispute(
            cx,
            parse(
                op,
                args,
                "{op, landing?, dispute?, reason?, outcome?, correction?, open?, relayed_by?, evidence?, question?, session_ref?}",
            )?,
        ),
        "policy" => policy(cx, parse(op, args, "{op, doc?, view?}")?),
        "tag" => tag(
            cx,
            parse(
                op,
                args,
                "{version, landing?, message?, relayed_by?, evidence?, question?, session_ref?}",
            )?,
        ),
        "import" => import(
            cx,
            parse(op, args, "{dir, view, md?, dry_run?, expected_source?}")?,
        ),
        "reindex" => {
            parse::<NoArgs>(op, args, "{}")?;
            reindex(cx)
        }
        "fsck" => fsck(cx, parse(op, args, "{clean_quarantine?, verbose?}")?),
        "compact" => compact(cx, parse(op, args, "{dry_run?}")?),
        "view" => view_api::run_view(
            cx.engine,
            cx.session,
            cx.human,
            &cx.session.default_view(),
            parse(
                op,
                args,
                "{op, name?, from?, from_file?, brief?, base?, pin?, view?, views?, changes?, cascade?, a?, b?, all?, stale?, reason?, owner?: {actor, run?}, none?, target?, block?, landed?, max_tokens?, relayed_by?, evidence?, question?, session_ref?}; op is create, fork, include, exclude, replay, compare, list, show, close, own, resolve or undo; own {name, owner?: {actor, run?}, none?, evidence, question?, session_ref?}",
            )?,
        ),
        "wc_view" => wc_view(cx, parse(op, args, "{view?, ids?, blobs_dir?}")?),
        "wc_commit" => wc_commit(
            cx,
            parse(
                op,
                args,
                "{view, ops, nonce, rewrite, message?, implements?, editorial?, brief?, max_tokens?}",
            )?,
        ),
        "wc_nonce" => wc_nonce(
            cx,
            parse(op, args, "{view, nonce, rewrite, recent?, since?}")?,
        ),
        "intent" => intent::run_intent(
            cx.engine,
            cx.session,
            parse(
                op,
                args,
                "{op, view?, area?, blocks?, angle?, ttl?, intent?, block?, actor?, include_expired?}",
            )?,
        ),
        "alt" => alt::run_alt(
            cx.engine,
            cx.session,
            parse(
                op,
                args,
                "{op, title?, question?, members?, set?, label?, view?, member?, reason?, all?}",
            )?,
        ),
        "tensions" => {
            let req: TensionsRequest = parse(
                op,
                args,
                "{scope?, kind?, severity?, status?, view?, area?, involving?, reviews?, max_tokens?}",
            )?;
            check_max_tokens(req.max_tokens)?;
            run_tensions(cx.engine, cx.session, req)
        }
        "resolve" => run_resolve(
            cx.engine,
            cx.session,
            cx.human,
            parse(
                op,
                args,
                "{tension?, mention?, dismiss?, restore?, scope?, accept?}",
            )?,
        ),
        "review" => review(cx, args),
        "wc_put_blob" => wc_put_blob(cx, parse(op, args, "{path}")?),
        "coverage" => coverage(cx, parse(op, args, "{scope?, path?, max_tokens?}")?),
        "inbox" => {
            let req: InboxRequest = parse(op, args, "{since?, ack?, max_tokens?}")?;
            check_max_tokens(req.max_tokens)?;
            run_inbox(cx.engine, cx.session, req)
        }
        "site_url" => site_url(cx, parse(op, args, "{scope?, profile?, only?}")?),
        "pending" => pending(cx, parse(op, args, "{max_tokens?, session_ref?}")?),
        "plan" => plan(
            cx,
            parse(
                op,
                args,
                "{view?, proposal?, landing?, decision?, answers?, max_tokens?, page?}",
            )?,
        ),
        "reaffirm" => reaffirm(
            cx,
            parse(op, args, "{ids?, because?, targets?, reason, view?}")?,
        ),
        "repin" => repin(cx, parse(op, args, "{id, targets?, code?, view?}")?),
        "answer" => answer(
            cx,
            parse(
                op,
                args,
                "{ref?, option?, card_hash?, note?, brief?, relayed_by?, evidence?, question?, session_ref?, kind?, all_recommended?}",
            )?,
        ),
        "sign" => sign(cx, parse(op, args, "{target, kind?}")?),
        "key_show" => key_show(cx, parse(op, args, "{}")?),
        "remote" => remote(cx, parse(op, args, "{op, name?, url?, mode?, level?}")?),
        "key_bind" => key_bind(cx, parse(op, args, "{kind, label?, remote?}")?),
        "key_retire" => key_retire(cx, parse(op, args, "{key, remote?}")?),
        "key_revoke" => key_revoke(cx, parse(op, args, "{key, compromised_since?, remote?}")?),
        // the coordinator's own strict request; every surface reaches the one publish helper,
        // the direct route (`--no-daemon`) included
        "publish" => {
            let req = parse(op, args, "{tag, to, site, keep_latest?}")?;
            publish::run(cx.engine.read(), &cx.engine.root(), cx.session, req)
        }
        // the sync coordinator holds the writer only for its local steps; a move that removes
        // landings returns the person's card first
        "push" => {
            let inputs = parse(
                op,
                args,
                "{remote?, views?, force?, restore?, card_hash?, answer?, relayed_by?, evidence?, question?, session_ref?}",
            )?;
            sync::push(cx.engine, &cx.engine.root(), &sync_who(cx), inputs)
        }
        // a dump fetch (D-7CDEQ) checks the keys it was given first: a false bool counts
        "pull" => {
            if let Some(keys) = args.as_object() {
                let given: Vec<&str> = keys.keys().map(String::as_str).collect();
                rdy_mcp::tools::check_dump_inputs(&given)?;
            }
            let inputs = parse(
                op,
                args,
                "{remote?, views?, take?, strict?, dump?, out?, url?, card_hash?, answer?, relayed_by?, evidence?, question?, session_ref?}",
            )?;
            sync::pull(cx.engine, &cx.engine.root(), cx.cwd, &sync_who(cx), inputs)
        }
        // a restore reads only the dump and its temporary store: the project gives the remote
        "restore" => {
            let req = parse(
                op,
                args,
                "{dump, remote?, card_hash?, answer?, relayed_by?, evidence?, question?, session_ref?}",
            )?;
            sync::restore(cx.engine, &cx.engine.root(), &sync_who(cx), req)
        }
        "instructions" => instructions(cx, parse(op, args, "{full?, load?, profiles?, part?}")?),
        "links" => links(cx, parse(op, args, "{op?, alias?}")?),
        "hook" => hook::hook(cx, &args, run),
        _ => Err(RdyError::new(
            E_BAD_INPUT,
            format!("unknown op {op:?}"),
            format!("one of: {}", OPS.join(", ")),
        )),
    }
}

/// The caller of a sync op at the command line: not implicit, so the relay flags name the relay.
fn sync_who<'a>(cx: &'a OpContext<'a>) -> sync::Who<'a> {
    sync::Who {
        session: cx.session,
        person: cx.human,
        implicit: false,
    }
}

/// `E_LIMIT` for a `max_tokens` over `MAX_TOKENS_LIMIT`, as the MCP tools refuse it.
fn check_max_tokens(max_tokens: Option<usize>) -> Result<(), RdyError> {
    match max_tokens {
        Some(n) if n > MAX_TOKENS_LIMIT => Err(RdyError::new(
            E_LIMIT,
            format!("max_tokens {n} is over the limit of {MAX_TOKENS_LIMIT}"),
            format!("ask for at most {MAX_TOKENS_LIMIT} tokens"),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod wx33f_tests {
    use super::resolve_path;
    use std::path::Path;

    #[test]
    fn wx33f_a_rooted_path_without_a_drive_is_spelled_natively() {
        // Unix: `/x` is absolute and a relative path goes under the working directory.
        let cwd = if cfg!(windows) {
            Path::new(r"C:\work\dir")
        } else {
            Path::new("/work/dir")
        };
        let root = resolve_path(cwd, "/");
        let text = root.to_string_lossy();
        if cfg!(windows) {
            assert_eq!(text, r"C:\", "the drive root of the working directory");
            assert_eq!(resolve_path(cwd, "/x/y").to_string_lossy(), r"C:\x\y");
        } else {
            assert_eq!(text, "/");
        }
        assert_eq!(resolve_path(cwd, "a/b"), cwd.join("a/b"));
    }
}
