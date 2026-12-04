//! conc1 (spec 15.3 area daemon): real concurrent clients over the socket; read-your-writes across
//! processes; reads never wait for a write; per-connection order holds under the pool; the lock
//! between direct mode and the daemon is clean.
use rdy_daemon::{Attempt, Client, Hello, PROTO_VERSION, Proto, RunDir, connect};
use rdy_engine::{E_INTERNAL, E_LOCKED};
use rdy_qa::daemon::{Served, human_command};
use rdy_qa::fixtures::{deep, output_within};
use rdy_qa::mcp::McpClient;
use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};

/// Each call's budget. These tests check what lands and in what order, not latency (that is
/// the perf tier's): on ext4 one `fdatasync` stalls for hundreds of ms while the other tests in
/// this binary flush, and eight agents queue their writes behind the one writer, so the default
/// 2 s budget failed `conc1_eight...` on the Linux bench with no defect behind it.
const CALL_BUDGET: Duration = Duration::from_secs(30);

/// A CLI command's hang guard: one still running at this budget is killed and the test fails.
/// A guard, not a speed check (the perf tier measures speed).
const HANG_BUDGET: Duration = Duration::from_secs(120);

#[test]
fn conc1_eight_mcp_proxies_and_a_cli_hammer_one_daemon() {
    let s = Served::new();
    let per = if deep() { 120 } else { 40 };
    let agents: Vec<_> = (0..8)
        .map(|a| {
            let mut c = McpClient::start_proxy(&s);
            std::thread::spawn(move || {
                let r = c.call_within("rdy_session", json!({"actor": format!("agent:a{a}"), "role": "writer"}), CALL_BUDGET);
                assert!(r.is_ok(), "agent {a} session: {r:?}");
                for i in 0..per {
                    let w = c.call_within("rdy_write", json!({"ops": [{"op": "create", "type": "doc", "fields": {"name": format!("a{a}-{i}"), "title": "A", "doc_type": "page"}}]}), CALL_BUDGET);
                    assert!(w.is_ok(), "agent {a} write {i}: {w:?}");
                    if i % 5 == 0 {
                        let o = c.call_within("rdy_overview", json!({}), CALL_BUDGET);
                        assert!(o.is_ok(), "agent {a} overview {i}: {o:?}");
                    }
                }
                c.calls()
            })
        })
        .collect();
    let cli = {
        let s_dir = s.dir.path().to_path_buf();
        let env = s.env_pairs();
        std::thread::spawn(move || {
            for i in 0..per {
                let name = format!("h{i}");
                let mut cmd = human_command(&s_dir, &env, &["--json", "new", "doc", &name]);
                let out = output_within(&mut cmd, HANG_BUDGET)
                    .unwrap_or_else(|e| panic!("a command hung: {e}"));
                assert!(
                    out.status.success(),
                    "cli write {i}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let mut cmd = human_command(&s_dir, &env, &["--json", "status"]);
                let out = output_within(&mut cmd, HANG_BUDGET)
                    .unwrap_or_else(|e| panic!("a command hung: {e}"));
                assert!(
                    out.status.success(),
                    "cli status {i}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        })
    };
    let calls: usize = agents.into_iter().map(|h| h.join().unwrap()).sum();
    cli.join().unwrap();
    assert!(calls >= 8 * (per + 1));
    let (ok, v) = s.json(&["--json", "status"]);
    assert!(ok, "{v}");
    for a in 0..8 {
        let view = v["views"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["name"] == format!("work-agent-a{a}"))
            .unwrap_or_else(|| panic!("view of agent {a} missing: {v}"));
        assert_eq!(view["changes"], per, "{v}");
    }
    assert_eq!(
        v["views"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["name"] == "work")
            .unwrap()["changes"],
        per
    );
    let (ok, f) = s.json(&["--json", "fsck"]);
    assert!(ok, "{f}");
}

/// The hang guard of each wait beside the long write: its setup calls, the write itself and
/// each read made while it runs. Far above the write alone (under 1 s), because a heavily
/// loaded machine stalls the write's syncs for longer than [`rdy_qa::mcp::DEADLINE`].
const LONG_WRITE_GUARD: Duration = Duration::from_secs(600);

/// The long writes allowed to place two reads inside one: a bound on the loop, not a rate. The
/// stretch from a write's first append to its publish is long beside two reads, so the first
/// write places them unless this process is starved right after the signal; reads that wait for
/// the write miss that stretch every time.
const WINDOW_ATTEMPTS: usize = 10;

/// The bytes in the log segments of the project at `dir`.
fn log_len(dir: &Path) -> u64 {
    std::fs::read_dir(dir.join(".rdy/store/segments"))
        .expect("the log's segments")
        .map(|e| {
            // asked of the file, not of the directory entry, which may be stale while it grows
            std::fs::metadata(e.expect("a segment").path())
                .expect("a segment's metadata")
                .len()
        })
        .sum()
}

/// One `status` read on `c`: how many changes the view `view` holds in the state it read.
async fn view_changes(c: &mut Client, view: &str) -> u64 {
    let v = tokio::time::timeout(LONG_WRITE_GUARD, c.ctl("status", json!({})))
        .await
        .unwrap_or_else(|_| panic!("a status read gave no answer within {LONG_WRITE_GUARD:?}"))
        .expect("status");
    v["views"]
        .as_array()
        .and_then(|all| all.iter().find(|x| x["name"] == view))
        .and_then(|x| x["changes"].as_u64())
        .unwrap_or_else(|| panic!("the view {view} in {v}"))
}

#[test]
fn conc1_reads_on_another_connection_answer_during_a_long_write() {
    let s = Served::new();
    let mut a = McpClient::start_proxy(&s);
    a.call_within(
        "rdy_session",
        json!({"actor": "agent:big", "role": "writer"}),
        LONG_WRITE_GUARD,
    );
    let w = a.call_within("rdy_write", json!({"ops": [{"op": "create", "type": "doc", "id": "$d", "fields": {"name": "big", "title": "B", "doc_type": "constraints"}}, {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "S"}}]}), LONG_WRITE_GUARD).ok();
    let section = w["created"]["$s"]
        .as_str()
        .expect("the section id")
        .to_string();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut c = rt.block_on(async {
        let hello = Hello {
            mcp_tools: None,
            rdy: PROTO_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            build: rdy_daemon::BUILD.to_string(),
            proto: Proto::Ctl,
            cwd: s.dir.path().into(),
            project: rdy_daemon::RunDir::of_project(s.dir.path())
                .project_id()
                .expect("the project's .rdy"),
        };
        let Attempt::Ready(mut c) = connect(&RunDir::of_project(s.dir.path()), &hello).await else {
            panic!("no daemon")
        };
        c.ctl("session", json!({"actor": null, "run": null}))
            .await
            .unwrap();
        c
    });
    const VIEW: &str = "work-agent-big";
    let mut worst = Duration::ZERO;
    for attempt in 0..WINDOW_ATTEMPTS {
        let before = rt.block_on(view_changes(&mut c, VIEW));
        let logged = log_len(s.dir.path());
        let ops: Vec<_> = (0..rdy_mcp::tools::MAX_OPS_PER_WRITE).map(|i| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Claim {attempt}.{i}.")})).collect();
        let id = a.next_id();
        a.send_raw_within(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "rdy_write", "arguments": {"ops": ops}}}).to_string(), LONG_WRITE_GUARD);
        // the signal that the writer is inside the write: its first append to the log, which
        // comes before the write publishes its state and replies
        let end = Instant::now() + LONG_WRITE_GUARD;
        while log_len(s.dir.path()) == logged {
            // the reply follows the append, so a reply with the log unchanged is a write that
            // appended nothing
            if a.drain(Duration::ZERO) > 0 && log_len(s.dir.path()) == logged {
                panic!(
                    "the big write replied and appended nothing: {}",
                    a.recv(id, Duration::ZERO)
                );
            }
            assert!(
                Instant::now() < end,
                "the big write appended nothing within {LONG_WRITE_GUARD:?}"
            );
            std::thread::yield_now();
        }
        // reads on another connection, made while the big write runs on the writer
        let read = rt.block_on(async {
            let mut read = vec![];
            for _ in 0..20 {
                let t = Instant::now();
                read.push(view_changes(&mut c, VIEW).await);
                worst = worst.max(t.elapsed());
            }
            read
        });
        let v = a.recv(id, LONG_WRITE_GUARD);
        assert!(
            v["result"].is_object() && v["result"]["isError"] != true,
            "the big write: {v}"
        );
        // the second read began after the first one answered: when it still reads the state
        // before the write, the first one answered while the write was in flight. (One read
        // alone proves nothing: a read that waited for the write may hold an older state.)
        if read[1] == before {
            // how fast those reads are is a perf-tier question (`daemon_read_during_big_write`):
            // a wall-clock bound here fails on a loaded machine, not on a defect
            eprintln!(
                "conc1: the worst status read beside the big write took {worst:?} (write {})",
                attempt + 1
            );
            return;
        }
    }
    panic!(
        "no status read on another connection answered while a big write was in flight: in each \
         of {WINDOW_ATTEMPTS} writes the second read after the write's first append already read \
         the written state"
    );
}

#[test]
fn conc1_read_your_writes_across_processes() {
    let s = Served::new();
    let mut m = McpClient::start_proxy(&s);
    m.call_within(
        "rdy_session",
        json!({"actor": "agent:r", "role": "reader", "view": "canon"}),
        CALL_BUDGET,
    );
    for i in 0..10 {
        let (ok, _) = s.json(&["--json", "new", "doc", &format!("d{i}")]);
        assert!(ok);
        let o = m
            .call_within("rdy_overview", json!({"scope": "work"}), CALL_BUDGET)
            .ok();
        let work = o["views"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "work")
            .unwrap();
        assert_eq!(
            work["changes"],
            i + 1,
            "the MCP process did not see the CLI's acknowledged write: {o}"
        );
    }
}

#[test]
fn conc1_two_connections_each_keep_their_own_order_under_the_pool() {
    let s = Served::new();
    let hs: Vec<_> = (0..2)
        .map(|k| {
            let mut c = McpClient::start_proxy(&s);
            std::thread::spawn(move || {
                c.call_within("rdy_session", json!({"actor": format!("agent:k{k}"), "role": "writer"}), CALL_BUDGET);
                let mut ids = vec![];
                for i in 0..60 {
                    let w = c.next_id();
                    c.send_raw(&json!({"jsonrpc": "2.0", "id": w, "method": "tools/call", "params": {"name": "rdy_write", "arguments": {"ops": [{"op": "create", "type": "doc", "fields": {"name": format!("k{k}-{i}"), "title": "K", "doc_type": "page"}}]}}}).to_string());
                    let r = c.next_id();
                    c.send_raw(&json!({"jsonrpc": "2.0", "id": r, "method": "tools/call", "params": {"name": "rdy_overview", "arguments": {}}}).to_string());
                    ids.push((w, r, i + 1));
                }
                let t = Instant::now();
                for (w, r, expect) in ids {
                    let b = || Duration::from_secs(60).saturating_sub(t.elapsed()).max(Duration::from_millis(1));
                    assert_eq!(c.recv_next(b())["id"], w);
                    let v = c.recv_next(b());
                    assert_eq!(v["id"], r);
                    let o: serde_json::Value = serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
                    let n = o["views"].as_array().unwrap().iter().find(|x| x["name"] == format!("work-agent-k{k}")).map(|x| x["changes"].as_u64().unwrap()).unwrap_or(0);
                    assert_eq!(n, expect as u64);
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
}

#[test]
fn conc1_direct_mode_and_the_daemon_contend_for_the_lock_cleanly() {
    let s = Served::new();
    let hs: Vec<_> = (0..4)
        .map(|t| {
            let s_dir = s.dir.path().to_path_buf();
            let env = s.env_pairs();
            std::thread::spawn(move || {
                let mut codes = vec![];
                for i in 0..12 {
                    let name = format!("x{t}-{i}");
                    let direct = (t + i) % 2 == 0;
                    let mut args = vec!["--json"];
                    if direct {
                        args.push("--no-daemon");
                    }
                    args.extend(["new", "doc", &name]);
                    let mut cmd = human_command(&s_dir, &env, &args);
                    let out = output_within(&mut cmd, HANG_BUDGET)
                        .unwrap_or_else(|e| panic!("a command hung: {e}"));
                    if !out.status.success() {
                        let v: serde_json::Value =
                            serde_json::from_slice(&out.stderr).unwrap_or(serde_json::Value::Null);
                        codes.push(v["code"].as_str().unwrap_or("?").to_string());
                    }
                }
                codes
            })
        })
        .collect();
    let codes: Vec<String> = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
    for c in &codes {
        assert!(c == E_LOCKED || c == rdy_daemon::E_DAEMON_START, "{c}");
        assert_ne!(c, E_INTERNAL);
    }
    let (ok, _) = s.json(&["--json", "status"]);
    assert!(ok, "the daemon serves at the end");
}

#[test]
fn msw6_a_protocol_error_is_not_a_success() {
    use rdy_qa::mcp::Reply;
    assert!(!Reply::RpcError(json!({"code": -32602, "message": "invalid params"})).is_ok());
    assert!(!Reply::ToolError(json!({"code": "E_LOCKED"})).is_ok());
    assert!(Reply::Ok(json!({})).is_ok());
}

#[test]
fn msw6_a_hung_command_is_killed_at_its_budget_not_waited_on() {
    let mut cmd = crate::daemon_children::child_fixture::fixture_command("hang");
    let r = rdy_qa::fixtures::output_within(&mut cmd, Duration::from_millis(200));
    assert!(
        r.is_err(),
        "a command past its budget is an error, not a wait: {r:?}"
    );
}
