//! r6203: fixed tool sets (D-PJE1F, D-6XAC2). A set changes discovery only: `tools/list` shows
//! the set, the router keeps every tool, and nothing a session does moves the list. The choice is
//! made once at start, from `rdy mcp --tools`, the user or local `mcp.tools`, or `full`.
use rdy_engine::RdyError;
use rdy_engine::engine::{Engine, Local};
use rdy_engine::instructions::{Caller, Contribution, LoadRequest, PersonHost};
use rdy_engine::kungfu;
use rdy_engine::mcp_tools::ToolSet;
use rdy_mcp::http::HttpMcp;
use rdy_mcp::notify::NotifyHub;
use rdy_qa::fixtures::project;
use rdy_qa::mcp::{DEADLINE, McpClient};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::oneshot;

const NOTE: &str = "Some tools in these rulesets are unlisted, not forbidden. Calls still work. Use rdy_schema {tool} for parameters. Change mcp.tools to list them.";

/// A fresh project, and a home for the person's places.
fn world() -> (tempfile::TempDir, tempfile::TempDir) {
    let (dir, r) = project();
    drop(r);
    (dir, tempfile::tempdir().expect("a home"))
}

fn user_config(home: &Path, text: &str) {
    let dir = home.join(".config").join("rdy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), text).unwrap();
}

fn local(dir: &Path, text: &str) {
    std::fs::write(dir.join(".rdy/local.yaml"), text).unwrap();
}

fn names(c: &mut McpClient) -> Vec<String> {
    c.tools()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

/// The tool names `set` lists, in the table's name order.
fn expected(set: &str) -> Vec<String> {
    let set = ToolSet::parse(set).unwrap();
    kungfu::TOOLS
        .iter()
        .filter(|p| set.lists(p.tool))
        .map(|p| p.tool.to_string())
        .collect()
}

fn session(c: &mut McpClient, role: &str) {
    c.call(
        "rdy_session",
        json!({"actor": "agent:r6203", "run": "r1", "role": role}),
    )
    .ok();
}

#[test]
fn r6203_full_core_read_and_custom_are_exact() {
    let (dir, home) = world();
    for (flag, count) in [
        ("full", 65),
        ("core", 31),
        ("read", 21),
        ("rdy:publish", 26),
        (" rdy:write , rdy:read", 11 + 2 + 8 + 8),
    ] {
        let mut c = McpClient::start_with_args(dir.path(), home.path(), &["--tools", flag]);
        let listed = names(&mut c);
        assert_eq!(listed.len(), count, "{flag}: {listed:?}");
        assert_eq!(listed, expected(flag), "{flag}");
        // the compact listing's order: sorted by name
        let mut sorted = listed.clone();
        sorted.sort();
        assert_eq!(listed, sorted, "{flag}");
        for always in ["rdy_session", "rdy_instructions", "rdy_brief"] {
            assert!(listed.iter().any(|n| n == always), "{flag}: {always}");
        }
    }
    // the default is the full listing, byte for byte
    // (one server at a time: a store has one owner)
    let (default_list, default_len) = {
        let mut default = McpClient::start_isolated(dir.path(), home.path());
        (default.tools_result(), names(&mut default).len())
    };
    let mut full = McpClient::start_with_args(dir.path(), home.path(), &["--tools", "full"]);
    assert_eq!(default_list, full.tools_result());
    assert_eq!(default_len, 65);
}

#[test]
fn r6203_calls_outside_the_set_still_work() {
    let create = json!([{"op": "create", "type": "doc", "fields": {
        "name": "page-r6203", "title": "A page", "doc_type": "page"}}]);
    let mut results = vec![];
    for flag in ["full", "read"] {
        let (dir, home) = world();
        let mut c = McpClient::start_with_args(dir.path(), home.path(), &["--tools", flag]);
        let listed = names(&mut c);
        assert_eq!(listed.iter().any(|n| n == "rdy_write"), flag == "full");
        // a reader is refused the same way whatever the listing says
        session(&mut c, "reader");
        let refused = c.call("rdy_write", json!({"ops": create.clone()}));
        let refused = refused.code().map(str::to_string);
        // a writer's write and an unlisted read both run
        session(&mut c, "writer");
        let wrote = c.call("rdy_write", json!({"ops": create.clone()}));
        assert!(wrote.code().is_none(), "{flag}: {wrote:?}");
        let tags = c.call("rdy_tags", json!({}));
        results.push((
            refused,
            wrote.code().map(str::to_string),
            tags.code().map(str::to_string),
        ));
    }
    assert_eq!(results[0], results[1], "a listing never changes an answer");
    assert!(results[0].0.is_some(), "a reader's write is refused");
}

#[test]
fn r6203_flag_config_and_setup_precedence() {
    let (dir, home) = world();
    // the default
    assert_eq!(
        names(&mut McpClient::start_isolated(dir.path(), home.path())).len(),
        65
    );
    // user config, then local over it, then the flag over both
    user_config(home.path(), "mcp:\n  tools: read\n");
    assert_eq!(
        names(&mut McpClient::start_isolated(dir.path(), home.path())).len(),
        21
    );
    local(dir.path(), "mcp:\n  tools: core\n");
    assert_eq!(
        names(&mut McpClient::start_isolated(dir.path(), home.path())).len(),
        31
    );
    let flagged = names(&mut McpClient::start_with_args(
        dir.path(),
        home.path(),
        &["--tools", "full"],
    ));
    assert_eq!(flagged.len(), 65);
    // a bad value warns and reads as full, at its level: the lower level does not answer
    local(dir.path(), "mcp:\n  tools: nope\n");
    assert_eq!(
        names(&mut McpClient::start_isolated(dir.path(), home.path())).len(),
        65
    );
    local(dir.path(), "mcp:\n  tools: 5\n");
    assert_eq!(
        names(&mut McpClient::start_isolated(dir.path(), home.path())).len(),
        65
    );
}

#[test]
fn r6203_listing_stays_fixed() {
    let (dir, home) = world();
    let mut c = McpClient::start_with_args(dir.path(), home.path(), &["--tools", "core"]);
    let before = c.tools_result();
    session(&mut c, "writer");
    // loading rules, changing the role and editing config move nothing
    c.call("rdy_instructions", json!({"load": ["rdy:publish"]}))
        .ok();
    session(&mut c, "reader");
    local(dir.path(), "mcp:\n  tools: read\n");
    user_config(home.path(), "mcp:\n  tools: rdy:publish\n");
    c.call("rdy_overview", json!({})).ok();
    assert_eq!(c.tools_result(), before);
    assert_eq!(names(&mut c).len(), 31);
    // no list-changed notice ever reaches the client
    // every reply above came after any notice the server would send, so the log is complete
    assert!(
        c.notifications()
            .iter()
            .all(|n| n["method"] != "notifications/tools/list_changed"),
        "{:?}",
        c.notifications()
    );
}

/// Says that an engine has closed its store: it is the engine's person host, which a [`Local`]
/// drops after its store. Nothing here reads a person layer.
struct Closed(Option<oneshot::Sender<()>>);

impl PersonHost for Closed {
    fn fetch(&self, _: &Path, _: &LoadRequest, _: &Caller) -> Result<Contribution, RdyError> {
        unreachable!("tools/list reads no person layer")
    }
}

impl Drop for Closed {
    fn drop(&mut self) {
        if let Some(closed) = self.0.take() {
            let _ = closed.send(());
        }
    }
}

/// An in-process HTTP server over an engine of its own.
struct Http {
    mcp: HttpMcp,
    engine: Weak<dyn Engine>,
    closed: oneshot::Receiver<()>,
    next: AtomicU64,
}

impl Http {
    fn over(dir: &Path) -> Http {
        let (tx, closed) = oneshot::channel();
        let local = Local::open(dir).unwrap();
        let engine: Arc<dyn Engine> = Arc::new(local.with_person_host(Arc::new(Closed(Some(tx)))));
        Http {
            engine: Arc::downgrade(&engine),
            mcp: HttpMcp::new(engine, NotifyHub::new()),
            closed,
            next: AtomicU64::new(0),
        }
    }

    fn mcp_engine(&self) -> Arc<dyn Engine> {
        self.engine.upgrade().expect("the server holds its engine")
    }

    /// Ends the server and waits until its store is closed. A request's task can outlive its
    /// reply and holds the engine until it ends, so dropping the server alone frees nothing.
    async fn close(self) {
        drop(self.mcp);
        tokio::time::timeout(DEADLINE, self.closed)
            .await
            .expect("the engine closes")
            .expect("the closing engine says so");
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let p = self
            .mcp
            .post(
                &[
                    ("host", "localhost"),
                    ("accept", "application/json, text/event-stream"),
                    ("content-type", "application/json"),
                    ("mcp-protocol-version", "2025-11-25"),
                ],
                body.to_string().into_bytes(),
            )
            .await;
        assert_eq!(p.status, 200, "{p:?}");
        p.reply()
    }

    async fn names(&self) -> Vec<String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": {}});
        let p = self
            .mcp
            .post(
                &[
                    ("host", "localhost"),
                    ("accept", "application/json, text/event-stream"),
                    ("content-type", "application/json"),
                    ("mcp-protocol-version", "2025-11-25"),
                ],
                body.to_string().into_bytes(),
            )
            .await;
        assert_eq!(p.status, 200, "{p:?}");
        p.reply()["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6203_http_uses_the_startup_key() {
    let (dir, _home) = world();
    local(dir.path(), "mcp:\n  tools: core\n");
    let first = Http::over(dir.path());
    assert_eq!(first.names().await, expected("core"));
    // a later edit moves nothing in the running server
    local(dir.path(), "mcp:\n  tools: read\n");
    assert_eq!(first.names().await, expected("core"));
    first.close().await;
    // a restart reads the key again
    let second = Http::over(dir.path());
    assert_eq!(second.names().await, expected("read"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r66025_a_closed_server_has_let_go_of_the_store() {
    let (dir, _home) = world();
    let server = Http::over(dir.path());
    // a request's task may outlive its reply and still hold the engine: hold it here for it
    let late = server.mcp_engine();
    let mut closing = std::pin::pin!(server.close());
    tokio::select! {
        biased;
        () = &mut closing => panic!("closed while the engine was still held"),
        () = std::future::ready(()) => {}
    }
    drop(late);
    closing.await;
    Local::open(dir.path()).expect("the store is free");
}

#[test]
fn r6203_projectless_exception_is_unchanged() {
    // outside any project: the same tools with and without a flag
    let (dir, home) = world();
    let outside = tempfile::tempdir().unwrap();
    let mut plain = {
        let mut cmd = rdy_qa::fixtures::rdy_command();
        rdy_qa::fixtures::isolate_person(&mut cmd, home.path(), &home.path().join(".config"));
        cmd.current_dir(outside.path()).args(["mcp", "--no-daemon"]);
        cmd.stderr(std::process::Stdio::piped());
        McpClient::launch(cmd)
    };
    let mut flagged = {
        let mut cmd = rdy_qa::fixtures::rdy_command();
        rdy_qa::fixtures::isolate_person(&mut cmd, home.path(), &home.path().join(".config"));
        cmd.current_dir(outside.path())
            .args(["mcp", "--no-daemon", "--tools", "read"]);
        cmd.stderr(std::process::Stdio::piped());
        McpClient::launch(cmd)
    };
    let (mut a, mut b) = (names(&mut plain), names(&mut flagged));
    a.sort();
    b.sort();
    assert_eq!(a, b);
    assert_eq!(a, ["rdy_instructions", "rdy_session"]);
    drop(dir);
}

#[test]
fn r6203_hidden_tools_get_one_instruction_note() {
    let (dir, home) = world();
    let notes = |reply: &Value| {
        reply["warnings"]
            .as_array()
            .map(|w| w.iter().filter(|x| x.as_str() == Some(NOTE)).count())
            .unwrap_or(0)
    };
    let mut full = McpClient::start_with_args(dir.path(), home.path(), &["--tools", "full"]);
    session(&mut full, "writer");
    let r = full
        .call("rdy_instructions", json!({"load": ["rdy:publish"]}))
        .ok();
    assert_eq!(notes(&r), 0, "{r}");
    drop(full);

    let mut core = McpClient::start_with_args(dir.path(), home.path(), &["--tools", "core"]);
    session(&mut core, "writer");
    // a ruleset whose tools are all listed, or none: no note
    let r = core
        .call("rdy_instructions", json!({"load": ["rdy:write"]}))
        .ok();
    assert_eq!(notes(&r), 0, "{r}");
    let r = core
        .call("rdy_instructions", json!({"load": ["rdy:diagrams"]}))
        .ok();
    assert_eq!(notes(&r), 0, "{r}");
    // a menu entry delivers nothing
    let r = core.call("rdy_instructions", json!({})).ok();
    assert_eq!(notes(&r), 0, "{r}");
    // an unlisted tool's ruleset: exactly one note, however many such rulesets load
    let r = core
        .call(
            "rdy_instructions",
            json!({"load": ["rdy:publish", "rdy:review", "rdy:read"]}),
        )
        .ok();
    assert_eq!(notes(&r), 1, "{r}");
}

#[test]
fn r6203_startup_input_is_bounded() {
    let (dir, home) = world();
    // an invalid flag refuses before a server starts
    let too_long = "a".repeat(1025);
    let thirteen = ["rdy:write"; 13].join(",");
    for (flag, message) in [
        ("nope", "unknown MCP tool set nope"),
        (too_long.as_str(), "MCP tool set exceeds 1024 bytes"),
        (thirteen.as_str(), "MCP tool set exceeds 12 ruleset ids"),
    ] {
        let mut cmd = rdy_qa::fixtures::rdy_command();
        cmd.args(["--json", "mcp", "--no-daemon", "--project"])
            .arg(dir.path())
            .args(["--tools", flag]);
        let out =
            rdy_qa::fixtures::output_within(&mut cmd, std::time::Duration::from_secs(60)).unwrap();
        assert!(!out.status.success());
        let text = String::from_utf8_lossy(&out.stderr).to_string()
            + &String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("E_BAD_INPUT"), "{text}");
        assert!(text.contains(message), "{text}");
        assert!(
            text.contains("use full, core, read, or comma-separated rdy: ruleset ids"),
            "{text}"
        );
    }
    // a config with a bad type, an unknown key, an over-long value or 13 elements: full
    for config in [
        "mcp:\n  tools: [core]\n".to_string(),
        "mcp:\n  tool: core\n".to_string(),
        format!("mcp:\n  tools: {too_long}\n"),
        format!("mcp:\n  tools: \"{thirteen}\"\n"),
    ] {
        local(dir.path(), &config);
        let mut c = McpClient::start_isolated(dir.path(), home.path());
        assert_eq!(names(&mut c).len(), 65, "{config}");
    }
}

#[test]
fn r6203_the_daemon_takes_the_flag_for_mcp_only() {
    use rdy_daemon::client::{Attempt, connect};
    use rdy_daemon::session::Proto;
    let h = rdy_qa::daemon::Hosted::new();
    let run = rdy_daemon::RunDir::of_project(h.dir.path());
    let rt = rdy_qa::daemon::Hosted::rt();
    // a ctl hello with a set is refused, and so is an mcp hello with a bad one
    let mut ctl = h.hello(Proto::Ctl);
    ctl.mcp_tools = Some("core".into());
    let mut bad = h.hello(Proto::Mcp);
    bad.mcp_tools = Some("rdy:nope".into());
    let mut long = h.hello(Proto::Mcp);
    long.mcp_tools = Some("x".repeat(1025));
    for (hello, message) in [
        (ctl, "mcp_tools requires an MCP connection"),
        (bad, "unknown MCP tool set rdy:nope"),
        (long, "MCP tool set exceeds 1024 bytes"),
    ] {
        match rt.block_on(connect(&run, &hello)) {
            Attempt::Refused(e) => {
                assert_eq!(e.code, "E_BAD_INPUT");
                assert_eq!(e.message, message);
            }
            Attempt::Starting(p) => {
                let waited = rt.block_on(p.wait(
                    std::time::Instant::now() + std::time::Duration::from_secs(60),
                    &mut |_| {},
                ));
                let Err(e) = waited else {
                    panic!("the hello was not refused: {message}");
                };
                assert_eq!(e.code, "E_BAD_INPUT");
                assert_eq!(e.message, message);
            }
            _ => panic!("the hello was not refused: {message}"),
        }
    }
}

#[test]
fn r6203_the_proxy_forwards_the_flag() {
    let s = rdy_qa::daemon::Served::new();
    let mut core = McpClient::start_proxy_with_args(&s, &["--tools", "core"]);
    assert_eq!(names(&mut core), expected("core"));
    // the daemon is shared: a connection with no flag takes the startup config
    let mut plain = McpClient::start_proxy(&s);
    assert_eq!(names(&mut plain).len(), 65);
    let mut read = McpClient::start_proxy_with_args(&s, &["--tools", "read"]);
    assert_eq!(names(&mut read), expected("read"));
}

/// D-6XAC2, D-PJE1F: over HTTP the listing is the same bytes on every start and call, an
/// unlisted tool answers, and success and error replies are minified JSON.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6203_http_listing_is_byte_stable_and_replies_are_minified() {
    let (dir, _home) = world();
    local(dir.path(), "mcp:\n  tools: read\n");
    let mut bytes = vec![];
    for _ in 0..2 {
        let http = Http::over(dir.path());
        for _ in 0..2 {
            bytes.push(http.rpc("tools/list", json!({})).await["result"].to_string());
        }
        for (tool, args, is_error) in [
            ("rdy_schema", json!({"tool": "rdy_write"}), false),
            ("rdy_schema", json!({"tool": "rdy_no_such_tool"}), true),
        ] {
            // every call names its session: no tool runs without one (E_NO_SESSION)
            let v = http
                .rpc(
                    "tools/call",
                    json!({"name": tool, "arguments": args,
                        "_meta": {"rdy/actor": "agent:r6203", "rdy/run": "r1"}}),
                )
                .await;
            let text = v["result"]["content"][0]["text"].as_str().expect("text");
            let parsed: Value = serde_json::from_str(text).expect("JSON text");
            assert_eq!(text, parsed.to_string(), "{tool}: not minified");
            assert_eq!(
                v["result"]["isError"] == json!(true),
                is_error,
                "{tool}: {v}"
            );
        }
        http.close().await;
    }
    assert!(bytes.windows(2).all(|w| w[0] == w[1]), "the listing moved");
    assert!(bytes[0].len() <= 48_000);
}
