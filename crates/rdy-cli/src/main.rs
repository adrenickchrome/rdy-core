//! The `rdy` command-line binary: every command a person or script runs against a project.
use clap::{ArgGroup, Parser, Subcommand};
use conn::{Conn, Env, bound_view, call, find_project, human_session, io_error, path_arg};
use output::{hash_short, print_error};
use rdy_daemon::ErrorReply;
use rdy_engine::wc::state::Place;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod alt_cmd;
mod auth_cmd;
mod brief_cmd;
mod brief_text;
mod compact_cmd;
mod config_cmd;
mod conn;
#[cfg(test)]
mod contract;
mod coverage_cmd;
mod diff_cmd;
mod diff_text;
mod dispute_cmd;
mod dump_cmd;
mod edit_cmd;
mod history_text;
mod hook_cmd;
mod inbox_cmd;
mod instructions_cmd;
mod intake_cmd;
mod intent_cmd;
mod land_cmd;
mod links_cmd;
mod output;
mod plan_cmd;
mod policy_cmd;
mod project_cmd;
mod publication_cmd;
mod publish_cmd;
mod read_cmd;
mod redact_cmd;
mod remote_cmd;
mod render_stream_cmd;
mod review_cmd;
mod rule_cmd;
mod search_cmd;
mod serve_cmd;
mod setup_cmd;
mod signing_cmd;
mod site_cmd;
mod stream_cmd;
mod sync_cmd;
mod tension_cmd;
mod trace_text;
mod upgrade_cmd;
mod view_cmd;
mod wc;

/// True for a preview build: the human version output carries the preview mark. Release 1 sets
/// it false. This is the only switch. Machine-read versions (the daemon hello, MCP serverInfo, dump headers, format
/// facts and the PDF producer) stay `env!("CARGO_PKG_VERSION")`.
const PREVIEW: bool = false;

/// The text of `rdy --version`, `-V` and `--json --version`.
const VERSION_TEXT: &str = if PREVIEW {
    concat!(env!("CARGO_PKG_VERSION"), " (preview)")
} else {
    env!("CARGO_PKG_VERSION")
};

#[derive(Parser)]
#[command(
    name = "rdy",
    version = VERSION_TEXT,
    about = "rdy stores what you intend and decided, and gives it to whoever needs it in a form they can use: a docs site for people, briefings and instructions for agents.",
    long_about = "Your intent, ready for anyone who needs it.\n\nrdy stores what you intend and decided, and gives it to whoever needs it in a form they can use: a docs site for people, briefings and instructions for agents."
)]
struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    /// Project directory (default: nearest ancestor containing .rdy/).
    #[arg(long, global = true)]
    project: Option<PathBuf>,
    /// Open the store in this process instead of going through the project's daemon (also on
    /// when RDY_NO_DAEMON=1).
    #[arg(long, global = true)]
    no_daemon: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Init(project_cmd::InitArgs),
    Status,
    Show(read_cmd::ShowArgs),
    Log(read_cmd::LogArgs),
    Impact(read_cmd::ImpactArgs),
    /// Explain why a block says what it says: the decisions that govern it, the sources it reflects, their lineage and premises, the landing that introduced it and the landings that accepted them. The chat path is rdy_trace.
    Trace(read_cmd::TraceArgs),
    /// Brief on a file, a directory or a block of the working copy (and record the briefing for the next commit), or on a file in a linked code repo with --code.
    #[command(group(ArgGroup::new("what").required(true).multiple(false).args(["target", "code"])))]
    Brief(brief_cmd::BriefArgs),
    /// Find text in blocks: a literal (or, with --regex, a pattern) in every block's body and string fields.
    Search(search_cmd::SearchArgs),
    /// Compare two scopes block by block, older to newer. With one scope, rdy supplies the other side. The chat path is rdy_diff.
    Diff(diff_cmd::DiffArgs),
    /// Filter blocks with an expression, such as type = decision and status = live. The chat path is rdy_query.
    #[command(long_about = diff_cmd::q_long_about())]
    Q(diff_cmd::QArgs),
    /// List the suspects in a scope (default canon), as rdy_suspects does.
    Suspects(read_cmd::SuspectsArgs),
    /// Read a change plan, or answer its items: rdy plan [--view <view> | --proposal <P-x@n> | --landing <hash> | --decision <id>], or rdy plan confirm|defer|done <item>... [--reason <text>]. The answers are recorded together or not at all. The chat path is rdy_plan.
    Plan(plan_cmd::PlanArgs),
    /// Re-affirm suspect decisions that still hold, with a reason: rdy reaffirm <id>... or --because <id>. The decisions are briefed whole. The chat path is rdy_write with a reaffirm op.
    Reaffirm(plan_cmd::ReaffirmArgs),
    /// Repin a block's references and links to their current versions, or with --code record the code its reflects globs match. The block is briefed first. The chat path is rdy_write with a repin op.
    Repin(plan_cmd::RepinArgs),
    Propose(land_cmd::ProposeArgs),
    /// Request content removal: report what removing the targets would erase (--dry-run), or
    /// record the request in a view. Recording erases nothing: propose the view, and a person
    /// approves it (rdy approve, or the card relayed). The chat path is rdy_redact.
    Redact(redact_cmd::RedactArgs),
    /// Approve a proposal version: P-<id>@<n>, P-<id> (its latest version) or a version hash.
    Approve(land_cmd::ApproveArgs),
    /// Land a ready version that the authority policy accepts, as an agent session. A person approves with rdy approve. The chat path is rdy_land
    Land(land_cmd::LandArgs),
    /// Open, resolve and list disputes of landings. A person's act: an agent session relays it with the person's words (--relayed-by and --evidence). The chat path is rdy_dispute
    Dispute {
        #[command(subcommand)]
        cmd: dispute_cmd::DisputeCmd,
    },
    /// Start the authority policy: write a proposed decision and the policy block under the doc, then propose them for a person to approve. The chat path is rdy_policy
    Policy {
        #[command(subcommand)]
        cmd: policy_cmd::PolicyCmd,
    },
    /// Create, fork, include, replay, exclude, resolve, compare, list, show, close and hand over
    /// views.
    View {
        #[command(subcommand)]
        cmd: view_cmd::ViewCmd,
    },
    /// Create, change, list, compare and abandon alternative sets: views that answer one question.
    Alt {
        #[command(subcommand)]
        cmd: alt_cmd::AltCmd,
    },
    /// Post, renew, withdraw and list intents: advisory notes on what you mean to change.
    Intent {
        #[command(subcommand)]
        cmd: intent_cmd::IntentCmd,
    },
    /// List tensions: disagreements between in-flight changes, with canon, or inside canon.
    Tensions(tension_cmd::TensionsArgs),
    /// Dismiss a tension with a reason, dismiss or restore a passing entity mention
    /// (--mention <block> <entity> with --dismiss or --restore), or accept the reviewers' advice
    /// to block on a proposal version's semantic tensions (--accept P-x@n). A tension is
    /// otherwise resolved by a change.
    Resolve(tension_cmd::ResolveArgs),
    /// Print your inbox: the events and tension moves since your cursor. The first call starts it; --ack moves your cursor past the entries shown. The chat path is rdy_inbox.
    Inbox(inbox_cmd::InboxArgs),
    // the about is given in full: a doc comment would lose its closing period
    #[command(
        about = "List, run or request authoring checks, and list their requests and verdicts. Checks inform the approval card."
    )]
    Review {
        #[command(subcommand)]
        cmd: review_cmd::ReviewCmd,
    },
    /// Add, edit or remove a rule from the person's words, or answer a card that one of them returned. The rule goes to your own rules (the meta project) or to this project. An agent only relays the person's words (--relayed-by with --evidence). The CLI has no Later. The chat path is rdy_rule.
    Rule {
        #[command(subcommand)]
        cmd: rule_cmd::RuleCmd,
    },
    /// Read the repo links of this project: each link with its alias, repo, state (none, delivered or revoked), last delivery and the pins that are behind. `rdy links show <alias>` lists what a link delivers; `rdy links refs [<alias>]` lists the pins of canon to cited content. A cited block reads as rdy show <alias>:<id>. It writes nothing; a delivery moves no pin, and an adopt card in rdy pending asks the person. The chat path is rdy_links.
    Links(links_cmd::LinksArgs),
    /// Supersede a local decision by its adopted copy, the cited decision <alias>:<id> that its home project delivered back. The old decision becomes superseded by the cited one, and its dependents get rebind items. A person approves the landing. The chat path is rdy_supersede with adopted_as.
    AdoptUpstream(links_cmd::AdoptUpstreamArgs),
    /// Print what waits for the person: the cards of the "needs you" queue, then the versions that are not ready. The chat path is rdy_pending.
    Pending(intake_cmd::PendingArgs),
    /// Answer one card of the queue: rdy answer <ref> <option> [--card <hash>], or rdy answer --all-recommended <ref>... A person answers as themselves; an agent only by relaying the person's words (--relayed-by with --evidence). The CLI has no Later. The chat path is rdy_answer.
    Answer(intake_cmd::AnswerArgs),
    /// Print the coverage report: the score per dimension, the lowest pages, and each coverage issue with its fix
    Coverage(coverage_cmd::CoverageArgs),
    /// Undo the newest op of this session on a view, or the named op. The commits of one
    /// import undo and redo together; rdy view exclude takes out one change.
    Undo(view_cmd::UndoArgs),
    /// Name a landing (default: canon's head) as a version, e.g. v1.2.0. Approver only.
    Tag(land_cmd::TagArgs),
    /// List versions, oldest first.
    Tags,
    // the about is given in full: a doc comment would lose its closing period
    #[command(about = "Create a folder, doc, or publication profile.")]
    New {
        #[command(subcommand)]
        what: edit_cmd::NewCmd,
    },
    /// Check a publication profile's output: its selection, its references outside the selection, and the changes against a baseline.
    Publication {
        #[command(subcommand)]
        cmd: publication_cmd::PublicationCmd,
    },
    /// Upload a tag's publication to a publish remote's hub site as a candidate. The site selects the profile, and the tagged profile gives the audience. Prints the candidate and the link to its disclosure review on the hub, which authorizes publication. The chat path is rdy_publish. Through the daemon, hub sign-ins come from the daemon's user config: after changing XDG_CONFIG_HOME, run rdy serve --stop.
    Publish(publish_cmd::PublishArgs),
    /// Push canon, and the views you name with --view, to a share remote's hub repo, or restore a dump into it with --restore. A forced push that moves hub canon, and a restore into a hub repo that holds canon, ask for your confirmation first. The chat path is rdy_push. Through the daemon, hub sign-ins come from the daemon's user config: after changing XDG_CONFIG_HOME, run rdy serve --stop.
    Push(sync_cmd::PushArgs),
    /// Pull canon, and the views you name with --view, from a share remote's hub repo. Local landings replay on hub canon in a pull view; --take moves local canon to hub canon with no replay and asks for your confirmation first. The chat path is rdy_pull. Through the daemon, hub sign-ins come from the daemon's user config: after changing XDG_CONFIG_HOME, run rdy serve --stop.
    Pull(sync_cmd::PullArgs),
    /// List the folder and doc tree.
    Ls(read_cmd::LsArgs),
    Edit(edit_cmd::EditArgs),
    /// Print the link to the live docs site; open it in a browser. Pages update by themselves as the scope changes.
    Site(site_cmd::SiteArgs),
    Render(site_cmd::RenderArgs),
    /// Print the docs as one PDF, one HTML file or a Markdown tree (--format pdf, html or md).
    Export(site_cmd::ExportArgs),
    /// Import a tree into a view.
    ///
    /// A writer session may import; a person approves imported decision statuses before landing.
    Import(site_cmd::ImportArgs),
    /// Write the whole project, with its history, views and proposals, to one dump file; every hash is kept.
    Dump(dump_cmd::DumpArgs),
    /// Rebuild a project from a dump in a directory with no store (default: the current directory); every hash is kept.
    ///
    /// To move a project across a store format change, in this order: close every session on this project; with rdy 0.3.0 or a later rdy that reads store format <n>, run rdy dump --out <file>, then rdy serve --stop; move .rdy/store aside; then run rdy load <file> . with this rdy.
    Load(dump_cmd::LoadArgs),
    /// Make a new project from a project directory, a dump file or a hub URL, in a directory with no store (default: --project, else the current directory); every hash is kept, and the clone records its origin. --fork gives the clone a new repo id. An https source clones that hub repo, with its settings and a share remote named hub; a hub clone never forks.
    Clone(dump_cmd::CloneArgs),
    Reindex,
    Fsck(project_cmd::FsckArgs),
    // the about is given in full: a doc comment would lose its closing period
    #[command(
        about = "Free disk space used by removed payloads and repeated byte runs. The chat path is rdy_compact."
    )]
    Compact(compact_cmd::CompactArgs),
    // the about is given in full: a doc comment would lose its closing period
    #[command(about = "Inspect or upgrade this project's store.")]
    Upgrade(upgrade_cmd::UpgradeArgs),
    /// Run the MCP server over stdio. With no project and no working-copy pointer, it serves the
    /// meta project; with no meta project either, only rdy_session and rdy_instructions.
    Mcp(serve_cmd::McpArgs),
    /// Print the instructions for agents, as rdy_instructions gives them: the required rules of
    /// the project and the meta project in full, the rulesets you load, and the menu of every
    /// ruleset with its estimated tokens. Only landed rules are given. The chat path is
    /// rdy_instructions.
    Instructions(instructions_cmd::InstructionsArgs),
    /// Create your own empty rules project if none exists, then write the three-line stub that
    /// tells agents to call rdy_session and rdy_instructions into CLAUDE.md and AGENTS.md of the
    /// project root, before your own text. Outside a project, and in your rules project, it
    /// writes no stub. A file that has the stub is left alone, and the stub of rdy 0.43.0 to
    /// 0.45.0 is replaced in place. With --code-hook <repo> or --edit-hook claude-code it then
    /// installs that optional warning hook; it installs no hook unless asked.
    Setup(setup_cmd::SetupArgs),
    /// The two optional local warning hooks: check an action with the shared check, install or
    /// remove a hook, and the entry points the installed hooks run. A hook warns and never
    /// refuses a commit or an edit. The chat path is rdy_hook.
    Hook {
        #[command(subcommand)]
        cmd: hook_cmd::HookCmd,
    },
    /// Lint a doc file, a _folder.yaml or a directory without touching the store. Inside a
    /// checkout, with no path or a path in the working tree, it lints the working copy against
    /// the bound view; the working copy carries no format number. A new entry needs no id, and a
    /// file rdy does not read is a warning. Commit rewrites the committed files in canonical form
    /// and drops their YAML comments.
    Check(project_cmd::CheckArgs),
    Pack {
        #[command(subcommand)]
        cmd: project_cmd::PackCmd,
    },
    /// Keys: short names for docs and folders.
    Keys {
        #[command(subcommand)]
        cmd: project_cmd::KeysCmd,
    },
    /// Sign an existing landing or tag through your SSH agent: a person signs their own act, an agent a relay or the person's relayed act. Works when signing.sign is never. The chat path is rdy_sign.
    Sign(signing_cmd::SignArgs),
    /// Signing keys: show the configured person and agent keys (rdy key show), or bind, retire or revoke a key on the selected remote's hub. The chat paths are rdy_key_show, rdy_key_bind, rdy_key_retire and rdy_key_revoke. Through the daemon, hub sign-ins come from the daemon's user config: after changing XDG_CONFIG_HOME, run rdy serve --stop.
    Key {
        #[command(subcommand)]
        cmd: signing_cmd::KeyCmd,
    },
    /// Internal: render one site or Markdown artifact from a render request on standard input
    /// (a JSON prelude, then one tag history stream) to standard output, with no project.
    #[command(hide = true)]
    RenderStream,
    /// Check upload batches without a store.
    Stream {
        #[command(subcommand)]
        cmd: stream_cmd::StreamCmd,
    },
    /// Run the project's daemon in the foreground (every other command starts one as needed).
    Serve(serve_cmd::ServeArgs),
    /// Show the settings in effect, one row per key (no daemon is started).
    Config(config_cmd::ConfigArgs),
    /// Remotes: list them, add or remove one at a config level, or change its mode. Offline: no hub is contacted. The chat path is rdy_remote. Through the daemon, a user-level remote is the daemon's user config: after changing XDG_CONFIG_HOME, run rdy serve --stop.
    Remote {
        #[command(subcommand)]
        cmd: remote_cmd::RemoteCmd,
    },
    /// Hub sign-in: start one (a confirmation card first), show its state, sign out, or list the saved sign-ins. No project or daemon is needed. The chat path is rdy_auth.
    Auth {
        #[command(subcommand)]
        cmd: auth_cmd::AuthCmd,
    },
    #[command(flatten)]
    Wc(wc::WcCmd),
}

fn run(cli: Cli, env: &Env, projectless: bool) -> Result<(Value, String), ErrorReply> {
    let as_json = cli.json;
    match cli.cmd {
        Cmd::Config(a) => config_cmd::run(&env.project, a.show_origin),
        Cmd::Stream { .. } | Cmd::RenderStream => {
            unreachable!("handled before the project is found")
        }
        Cmd::Wc(c) => wc::run(c, env),
        Cmd::Init(a) => project_cmd::init(env, a, cli.project),
        Cmd::Mcp(a) => serve_cmd::mcp(env, projectless, a.http_config, a.tools.as_deref(), as_json),
        Cmd::Instructions(a) => instructions_cmd::run(env, a, projectless),
        Cmd::Pack { cmd } => project_cmd::pack(env, cmd),
        Cmd::Keys { cmd } => project_cmd::keys(env, cmd),
        Cmd::Sign(a) => signing_cmd::sign(env, a),
        Cmd::Key { cmd } => signing_cmd::key(env, cmd),
        Cmd::Remote { cmd } => remote_cmd::remote(env, cmd),
        Cmd::Status => read_cmd::status(env, as_json),
        Cmd::Show(a) => read_cmd::show(env, a),
        Cmd::New { what } => edit_cmd::new(env, what),
        Cmd::Publication { cmd } => publication_cmd::publication(env, cmd),
        Cmd::Publish(a) => publish_cmd::publish(env, a),
        Cmd::Push(a) => sync_cmd::push(env, a, as_json),
        Cmd::Pull(a) => sync_cmd::pull(env, a, as_json),
        Cmd::Ls(a) => read_cmd::ls(env, a),
        Cmd::Log(a) => read_cmd::log(env, a),
        Cmd::Impact(a) => read_cmd::impact(env, a),
        Cmd::Trace(a) => read_cmd::trace(env, a),
        Cmd::Brief(a) => brief_cmd::brief(env, a),
        Cmd::Search(a) => search_cmd::search(env, a),
        Cmd::Diff(a) => diff_cmd::diff(env, a),
        Cmd::Q(a) => diff_cmd::q(env, a),
        Cmd::Suspects(a) => read_cmd::suspects(env, a),
        Cmd::Plan(a) => plan_cmd::plan(env, a),
        Cmd::Reaffirm(a) => plan_cmd::reaffirm(env, a),
        Cmd::Repin(a) => plan_cmd::repin(env, a),
        Cmd::Propose(a) => land_cmd::propose(env, a),
        Cmd::Redact(a) => redact_cmd::redact(env, a),
        Cmd::Approve(a) => land_cmd::approve(env, a, as_json),
        Cmd::Land(a) => land_cmd::land(env, a),
        Cmd::Dispute { cmd } => dispute_cmd::dispute(env, cmd),
        Cmd::Policy { cmd } => policy_cmd::policy(env, cmd),
        Cmd::View { cmd } => view_cmd::view(env, cmd),
        Cmd::Alt { cmd } => alt_cmd::alt(env, cmd),
        Cmd::Intent { cmd } => intent_cmd::intent(env, cmd),
        Cmd::Tensions(a) => tension_cmd::tensions(env, a),
        Cmd::Resolve(a) => tension_cmd::resolve(env, a),
        Cmd::Inbox(a) => inbox_cmd::inbox(env, a),
        Cmd::Review { cmd } => review_cmd::review(env, cmd),
        Cmd::Rule { cmd } => rule_cmd::rule(env, cmd, projectless),
        Cmd::Links(a) => links_cmd::links(env, a),
        Cmd::AdoptUpstream(a) => links_cmd::adopt_upstream(env, a),
        Cmd::Pending(a) => intake_cmd::pending(env, a),
        Cmd::Answer(a) => intake_cmd::answer(env, a),
        Cmd::Coverage(a) => coverage_cmd::coverage(env, a),
        Cmd::Undo(a) => view_cmd::undo(env, a),
        Cmd::Tag(a) => land_cmd::tag(env, a),
        Cmd::Tags => read_cmd::tags(env),
        Cmd::Edit(a) => edit_cmd::run_edit(env, a),
        Cmd::Site(a) => site_cmd::site(env, a),
        Cmd::Render(a) => site_cmd::render(env, a),
        Cmd::Export(a) => site_cmd::export(env, a),
        Cmd::Import(a) => site_cmd::import(env, a),
        Cmd::Dump(a) => dump_cmd::dump(env, a),
        Cmd::Load(a) => dump_cmd::load(env, a, cli.project),
        Cmd::Clone(a) => dump_cmd::clone(env, a, cli.project),
        Cmd::Reindex => project_cmd::reindex(env),
        Cmd::Fsck(a) => project_cmd::fsck(env, a),
        Cmd::Compact(a) => compact_cmd::compact(env, a),
        Cmd::Hook { cmd } => hook_cmd::run(env, cmd),
        Cmd::Check(_) | Cmd::Serve(_) | Cmd::Auth { .. } | Cmd::Upgrade(_) | Cmd::Setup(_) => {
            unreachable!("handled in main")
        }
    }
}

/// One configuration warning as the CLI prints it: `warning <code>: <message>; <fix>`.
pub(crate) fn config_warning_line(w: &rdy_schema::Issue) -> String {
    format!("warning {}: {}; {}", w.code, w.message, w.fix)
}

fn main() -> ExitCode {
    // first, while this process has one thread: the diagram crate's variables never reach it
    rdy_daemon::sys::scrub_mmdflux_environment_at_startup();
    // `rdy load` refuses a target a live daemon still serves; the engine asks this probe
    rdy_engine::load::set_daemon_probe(rdy_daemon::live_daemon);
    // hpb9: the render process reads its standard input alone: before clap (so an argument
    // error is its JSON refusal), the hub sign-in, the working directory, the project lookup, a
    // config, a store or a daemon
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(extra) = render_stream_cmd::invocation(&args) {
        return render_stream_cmd::render_stream(extra);
    }
    // the matches are kept: `rdy new finding` reads its options' order from them
    let matches = <Cli as clap::CommandFactory>::command().get_matches_from(args);
    let mut cli = <Cli as clap::FromArgMatches>::from_arg_matches(&matches).unwrap_or_else(|e| {
        e.format(&mut <Cli as clap::CommandFactory>::command())
            .exit()
    });
    if let Cmd::New { what } = &mut cli.cmd {
        edit_cmd::fill_evidence_at(what, &matches);
    }
    // the scan above finds every render-stream clap parses; this keeps the refusal if not
    if let Cmd::RenderStream = cli.cmd {
        return render_stream_cmd::render_stream(
            cli.json || cli.project.is_some() || cli.no_daemon,
        );
    }
    // hub sign-in reads the user config only: before the working directory, the project
    // lookup, a store or a daemon
    let cli = match cli {
        Cli {
            cmd: Cmd::Auth { cmd },
            json,
            ..
        } => return auth_cmd::run(cmd, json),
        cli => cli,
    };
    // m4a3: a hook's host entry point runs before every step that can fail the command: it
    // warns about its own failures and exits 0, so the commit or the edit goes ahead
    if let Cmd::Hook { cmd } = &cli.cmd
        && hook_cmd::is_host(cmd)
    {
        return hook_cmd::host(cmd, cli.json, cli.project.as_deref(), cli.no_daemon);
    }
    let as_json = cli.json;
    // ha15: a batch check opens no project, store, config or daemon, so it runs first
    if let Cmd::Stream { cmd } = cli.cmd {
        return stream_cmd::run(cmd, as_json);
    }
    // D-6XAC2: full tool help opens no project, store, config or daemon, so it runs first too
    if let Cmd::Mcp(a) = &cli.cmd
        && let Some(tool) = &a.describe
    {
        return match serve_cmd::mcp_describe(tool, a.http_config, a.tools.is_some()) {
            Ok((v, text)) => {
                if as_json {
                    println!("{v}");
                } else {
                    println!("{text}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                print_error(&e, as_json);
                ExitCode::FAILURE
            }
        };
    }
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            print_error(&io_error(e, "run from an existing directory"), as_json);
            return ExitCode::FAILURE;
        }
    };
    // ok11: store maintenance runs before any ordinary project connection: no project lookup,
    // working copy, config warning or daemon start comes first (D-WWAK7)
    if let Cmd::Upgrade(a) = &cli.cmd {
        return upgrade_cmd::upgrade(a, cli.project.as_deref(), &cwd, as_json);
    }
    let project = cli.project.clone().unwrap_or_else(|| find_project(&cwd));
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    let located = match Place::try_locate(&cwd) {
        Ok(p) => p,
        Err(e) => {
            print_error(&e.into(), as_json);
            return ExitCode::FAILURE;
        }
    };
    // ain5: `rdy setup` writes in the project root, or here outside every project
    if let Cmd::Setup(a) = &cli.cmd {
        let out = setup_cmd::choose(cli.project.as_deref(), &cwd)
            .and_then(|chosen| setup_cmd::setup(chosen, a));
        return match out {
            Ok((v, text)) => {
                if as_json {
                    println!("{v}");
                } else {
                    println!("{text}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                print_error(&e, as_json);
                ExitCode::FAILURE
            }
        };
    }
    // ain5: with no --project, `rdy mcp` and `rdy instructions` take the nearest project, else
    // the meta project, else none; an explicit project and every other command are as before
    let mut projectless = false;
    let project = match &cli.cmd {
        Cmd::Mcp(_) | Cmd::Instructions(_) if cli.project.is_none() => {
            match instructions_cmd::select(&cwd) {
                Ok(instructions_cmd::Selected::Project(p)) => p,
                Ok(instructions_cmd::Selected::Projectless) => {
                    projectless = true;
                    project
                }
                Err(e) => {
                    print_error(&e, as_json);
                    return ExitCode::FAILURE;
                }
            }
        }
        // a rule outside every project goes to the meta project; a project rule there has no project
        Cmd::Rule { .. } if cli.project.is_none() && instructions_cmd::discover(&cwd).is_none() => {
            projectless = true;
            project
        }
        _ => project,
    };
    let place = located
        .filter(|p| same(&p.project, &project))
        .unwrap_or_else(|| Place::main(&project));
    let env = Env {
        project,
        cwd,
        no_daemon: cli.no_daemon || std::env::var("RDY_NO_DAEMON").is_ok_and(|v| v == "1"),
        place: Some(place),
    };
    match &cli.cmd {
        Cmd::Check(a) => {
            return project_cmd::run_check(&env, a.path.as_deref(), a.pack.as_deref(), as_json);
        }
        Cmd::Serve(a) => {
            return serve_cmd::run_serve(
                &env,
                a.detach,
                a.stop,
                a.spawned,
                a.profile.as_deref(),
                as_json,
            );
        }
        _ => {}
    }
    // the config warnings print once per process on stderr; `rdy config --show-origin` and
    // `rdy status` carry them in their own output
    let own_warnings = match &cli.cmd {
        Cmd::Status | Cmd::Mcp(_) | Cmd::Instructions(_) => true,
        Cmd::Config(a) => a.show_origin && !as_json,
        // key show prints them after its three lines; bind, retire and revoke print them as
        // every other command does
        Cmd::Key {
            cmd: signing_cmd::KeyCmd::Show,
        } => !as_json,
        _ => false,
    };
    // `rdy push` exits non-zero when the hub refused canon or a view; what it prints is the same
    let is_push = matches!(cli.cmd, Cmd::Push(_));
    match run(cli, &env, projectless) {
        Ok((v, text)) => {
            if !own_warnings {
                for w in rdy_engine::config_levels::config_warnings_for_env(&env.project) {
                    eprintln!("{}", config_warning_line(&w));
                }
            }
            if v.is_null() {
            } else if as_json {
                println!("{v}");
            } else if !text.is_empty() {
                println!("{text}");
            }
            if is_push && sync_cmd::push_refused(&v) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => {
            print_error(&e, as_json);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// rpl31 (D-DAPR8, D-8VJAZ): `rdy links [show <alias> | refs [<alias>]]`, `rdy adopt-upstream
    /// <old> <alias>:<id> [--view <view>]` and `rdy new repo-link <alias> --parent <doc> --repo
    /// <id> --profile <id> [--title <text>] [--view <view>]` parse; the commands take no Later and
    /// no exchange between projects, and the hub's verbs are none of them.
    #[test]
    fn rpl31_links_adopt_upstream_and_new_repo_link_parse() {
        let parse = |args: &[&str]| {
            let mut all = vec!["rdy"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all)
        };
        assert!(matches!(
            parse(&["links"]),
            Ok(Cli {
                cmd: Cmd::Links(links_cmd::LinksArgs { cmd: None }),
                ..
            })
        ));
        let Ok(Cli {
            cmd: Cmd::Links(a), ..
        }) = parse(&["links", "show", "core"])
        else {
            panic!("links show parses");
        };
        assert_eq!(
            links_cmd::request(&a),
            serde_json::json!({"op": "show", "alias": "core"})
        );
        let Ok(Cli {
            cmd: Cmd::Links(a), ..
        }) = parse(&["links", "refs"])
        else {
            panic!("links refs parses");
        };
        assert_eq!(links_cmd::request(&a), serde_json::json!({"op": "refs"}));
        let Ok(Cli {
            cmd: Cmd::Links(a), ..
        }) = parse(&["links", "refs", "core"])
        else {
            panic!("links refs core parses");
        };
        assert_eq!(
            links_cmd::request(&a),
            serde_json::json!({"op": "refs", "alias": "core"})
        );
        let Ok(Cli {
            cmd: Cmd::Links(a), ..
        }) = parse(&["links"])
        else {
            panic!("links parses");
        };
        assert_eq!(links_cmd::request(&a), serde_json::json!({}));
        let Ok(Cli {
            cmd: Cmd::AdoptUpstream(a),
            ..
        }) = parse(&["adopt-upstream", "D-AAAAA", "core:D-BBBBB", "--view", "w"])
        else {
            panic!("adopt-upstream parses");
        };
        assert_eq!(
            links_cmd::adopt_request(&a),
            serde_json::json!({"old": "D-AAAAA", "adopted_as": "core:D-BBBBB", "view": "w"})
        );
        let Ok(Cli {
            cmd: Cmd::AdoptUpstream(a),
            ..
        }) = parse(&["adopt-upstream", "D-AAAAA", "core:D-BBBBB"])
        else {
            panic!("adopt-upstream parses");
        };
        assert_eq!(
            links_cmd::adopt_request(&a),
            serde_json::json!({"old": "D-AAAAA", "adopted_as": "core:D-BBBBB"})
        );
        assert!(matches!(
            parse(&[
                "new",
                "repo-link",
                "core",
                "--parent",
                "d-AAAAA",
                "--repo",
                "ab",
                "--profile",
                "pf-AAAAA"
            ]),
            Ok(Cli {
                cmd: Cmd::New {
                    what: edit_cmd::NewCmd::RepoLink { .. }
                },
                ..
            })
        ));
        // each of the three needs its arguments, and none has a Later, a take or an export
        for bad in [
            vec!["links", "show"],
            vec!["links", "bogus"],
            vec!["links", "--later"],
            vec!["links", "take"],
            vec!["links", "export"],
            vec!["links", "revoke"],
            vec!["adopt-upstream"],
            vec!["adopt-upstream", "D-AAAAA"],
            vec!["adopt-upstream", "D-AAAAA", "core:D-BBBBB", "--later"],
            vec!["new", "repo-link", "core"],
            vec![
                "new",
                "repo-link",
                "core",
                "--parent",
                "d-AAAAA",
                "--repo",
                "ab",
            ],
            vec!["take-delivery"],
        ] {
            let e = parse(&bad)
                .err()
                .unwrap_or_else(|| panic!("{bad:?} parses"));
            assert_eq!(e.exit_code(), 2, "{bad:?}");
        }
    }

    /// PRE task 2: machine-read versions stay plain; only the human `--version` output carries
    /// the preview mark.
    #[test]
    fn pre2_daemon_hello_version_stays_plain() {
        assert_eq!(conn::VERSION, env!("CARGO_PKG_VERSION"));
        assert!(!conn::VERSION.contains("preview"));
    }

    fn about_of(name: &str) -> String {
        let cmd = Cli::command();
        let sub = cmd
            .get_subcommands()
            .find(|c| c.get_name() == name)
            .unwrap_or_else(|| panic!("{name}"));
        sub.get_long_about()
            .or(sub.get_about())
            .map(|a| a.to_string())
            .unwrap_or_default()
    }

    /// POST-LAUNCH 51 (orchestrator ruling 2026-10-17): `rdy check`'s help names no export
    /// manifest format.
    #[test]
    fn rdx13_the_check_help_names_no_manifest_format() {
        let about = about_of("check");
        assert!(
            about.starts_with(
                "Lint a doc file, a _folder.yaml or a directory without touching the store. Inside a checkout"
            ),
            "{about}"
        );
        assert!(!about.contains("manifest"), "{about}");
        assert!(!about.contains("format 3"), "{about}");
    }

    /// rdx13 (D-KQ4CA, D-CC90E): `rdy redact <target>... --reason-class <class> --reason <text>
    /// [--dry-run] [--view <view>] [--max-tokens <n>]` sends the shared op's keys with its
    /// defaults (false, the session's view, 4000 tokens); neither it nor `rdy approve` takes a
    /// switch that skips the person.
    #[test]
    fn rdx13_redact_sends_the_shared_request() {
        let parse = |args: &[&str]| {
            let mut all = vec!["rdy"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all)
        };
        let Ok(Cli {
            cmd: Cmd::Redact(a),
            ..
        }) = parse(&[
            "redact",
            "p-AAAAA",
            "blob:00",
            "--reason-class",
            "secret",
            "--reason",
            "a leak",
        ])
        else {
            panic!("redact parses");
        };
        assert_eq!(
            redact_cmd::request(&a),
            serde_json::json!({"targets": ["p-AAAAA", "blob:00"], "reason_class": "secret",
                "reason": "a leak", "dry_run": false, "view": null, "max_tokens": null})
        );
        let Ok(Cli {
            cmd: Cmd::Redact(a),
            ..
        }) = parse(&[
            "redact",
            "p-AAAAA",
            "--reason-class",
            "legal",
            "--reason",
            "x",
            "--dry-run",
            "--view",
            "r1",
            "--max-tokens",
            "300",
        ])
        else {
            panic!("redact parses");
        };
        assert_eq!(
            redact_cmd::request(&a),
            serde_json::json!({"targets": ["p-AAAAA"], "reason_class": "legal", "reason": "x",
                "dry_run": true, "view": "r1", "max_tokens": 300})
        );
        // zero targets reach the op, which refuses them with its own text
        let Ok(Cli {
            cmd: Cmd::Redact(a),
            ..
        }) = parse(&["redact", "--reason-class", "secret", "--reason", "x"])
        else {
            panic!("redact parses");
        };
        assert_eq!(redact_cmd::request(&a)["targets"], serde_json::json!([]));
        for flag in ["--force", "--yes", "--policy", "--approve", "--apply"] {
            assert!(
                parse(&[
                    "redact",
                    "p-AAAAA",
                    "--reason-class",
                    "secret",
                    "--reason",
                    "x",
                    flag
                ])
                .is_err(),
                "{flag}"
            );
            assert!(parse(&["approve", "P-0123@1", flag]).is_err(), "{flag}");
        }
    }

    /// hpb15 (D-50JXR, D-8QV9G): `rdy publish <tag> --to <remote> --site <site>
    /// [--keep-latest <true|false>]` sends `keep_latest` only when the flag is given; any word
    /// but true or false, and any other option, is clap's own refusal.
    #[test]
    fn hpb15_publish_sends_keep_latest_only_when_given() {
        let parse = |args: &[&str]| {
            let mut all = vec!["rdy", "publish", "v1.0.0", "--to", "pub", "--site", "docs"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all)
        };
        let request = |args: &[&str]| match parse(args) {
            Ok(Cli {
                cmd: Cmd::Publish(a),
                ..
            }) => publish_cmd::request(&a),
            _ => panic!("publish parses: {args:?}"),
        };
        assert_eq!(
            request(&[]),
            serde_json::json!({"tag": "v1.0.0", "to": "pub", "site": "docs"})
        );
        for (word, b) in [("true", true), ("false", false)] {
            assert_eq!(
                request(&["--keep-latest", word]),
                serde_json::json!({"tag": "v1.0.0", "to": "pub", "site": "docs", "keep_latest": b})
            );
        }
        for word in ["yes", "no", "1", "0", "True", "on", ""] {
            let e = parse(&["--keep-latest", word]).err().expect(word);
            assert_eq!(e.kind(), clap::error::ErrorKind::InvalidValue, "{word}");
        }
        assert!(parse(&["--keep-latest"]).is_err(), "a value is required");
        for flag in [
            "--profile",
            "--audience",
            "--ratify",
            "--authorize",
            "--token",
            "--origin",
            "--format",
            "--out",
            "--force",
            "--resume",
        ] {
            let e = parse(&[flag, "x"]).err().expect(flag);
            assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument, "{flag}");
        }
        for missing in [
            vec!["rdy", "publish", "v1.0.0", "--site", "docs"],
            vec!["rdy", "publish", "v1.0.0", "--to", "pub"],
            vec!["rdy", "publish", "--to", "pub", "--site", "docs"],
        ] {
            assert!(Cli::try_parse_from(&missing).is_err(), "{missing:?}");
        }
    }

    /// hpb15: the text says candidate and points to the hub's review: the full profile id or
    /// implicit:org, then the result's warnings in the shared form, then the render warnings.
    #[test]
    fn hpb15_publish_text_names_the_candidate_and_its_review() {
        let v = serde_json::json!({"id": "pubc_1", "state": "candidate",
            "url": "https://hub.invalid/app/publications/pubc_1", "push": "p",
            "audience": "org", "record": {"profile": null},
            "inventory": {"selection_count": 7},
            "warnings": [{"severity": "warning", "code": "W_CONFIG_UNKNOWN", "block": null,
                "message": "unknown key x", "fix": "remove it"}],
            "render_warnings": ["a reference leaves the selection"], "review": "hub"});
        assert_eq!(
            publish_cmd::result_text(&v),
            "candidate pubc_1\nhttps://hub.invalid/app/publications/pubc_1\nprofile: implicit:org\naudience: org\nselected: 7 blocks\ndisclosure review: https://hub.invalid/app/publications/pubc_1\nwarning W_CONFIG_UNKNOWN: unknown key x; remove it\nwarning: a reference leaves the selection"
        );
        let mut v = v;
        v["record"]["profile"] = serde_json::json!({"id": "p-ABCDE", "version": "00"});
        v["warnings"] = serde_json::json!([]);
        v["render_warnings"] = serde_json::json!([]);
        v["audience"] = serde_json::json!("public");
        assert_eq!(
            publish_cmd::result_text(&v),
            "candidate pubc_1\nhttps://hub.invalid/app/publications/pubc_1\nprofile: p-ABCDE\naudience: public\nselected: 7 blocks\ndisclosure review: https://hub.invalid/app/publications/pubc_1"
        );
    }

    /// Final review M3: `rdy --help` names the mention form of `rdy resolve`, so a person finds
    /// `--mention <block> <entity>` with `--dismiss` or `--restore`.
    #[test]
    fn cc8_the_resolve_help_names_the_mention_form() {
        let cmd = Cli::command();
        let resolve = cmd
            .get_subcommands()
            .find(|c| c.get_name() == "resolve")
            .expect("resolve");
        let about = resolve
            .get_about()
            .map(|a| a.to_string())
            .unwrap_or_default();
        assert!(
            about.contains("--mention <block> <entity>")
                && about.contains("--dismiss")
                && about.contains("--restore"),
            "{about}"
        );
    }
}
