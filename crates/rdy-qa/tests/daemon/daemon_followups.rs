//! dfu1: the M2b demo's daemon rough edges.
use rdy_daemon::client::connect_or_start;
use rdy_daemon::client::{HELD_GRACE, connect_backoff, log_tail_since};
use rdy_daemon::proxy::InFlight;
use rdy_daemon::{E_DAEMON_START, RunDir};
use rdy_engine::Rdy;
use rdy_qa::daemon::{Hosted, Served};
use rdy_qa::daemon::{child_daemon_entry, client as client_opts, spawn_child_daemon};
use rdy_qa::mcp::McpClient;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The re-exec child of `dfu1_a_store_held_by_a_predecessor_that_is_exiting_is_waited_for`.
#[test]
fn dfu1_child() {
    child_daemon_entry();
}

#[test]
fn dfu1_in_flight_tracking_answers_exactly_the_unanswered_requests() {
    let mut f = InFlight::new();
    f.sent(br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#);
    f.sent(br#"{"jsonrpc":"2.0","id":"two","method":"tools/call","params":{}}"#);
    f.sent(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    f.sent(br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{}}"#);
    f.answered(br#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
    f.answered(br#"not json"#);
    assert_eq!(f.len(), 2);
    let gone: Vec<Value> = f
        .gone_lines()
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        gone.iter().map(|v| v["id"].clone()).collect::<Vec<_>>(),
        vec![json!("two"), json!(3)]
    );
    for v in &gone {
        assert_eq!(v["error"]["data"]["code"], "E_DAEMON_GONE");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("E_DAEMON_GONE")
        );
    }
}

#[test]
fn dfu1_a_dead_daemon_answers_every_in_flight_mcp_request() {
    let s = Served::new();
    let mut c = McpClient::start_proxy(&s);
    let r = c.call("rdy_session", json!({"actor": "agent:k", "role": "writer"}));
    assert!(r.code().is_none());
    let mut ids = vec![];
    for i in 0..20 {
        let id = c.next_id();
        let ops: Vec<Value> = (0..500)
            .map(|k| {
                json!({"op": "create", "type": "doc",
            "fields": {"name": format!("k{i}-{k}"), "title": "K", "doc_type": "page"}})
            })
            .collect();
        c.send_raw(
            &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "rdy_write", "arguments": {"ops": ops}}})
            .to_string(),
        );
        ids.push(id);
    }
    s.kill9();
    for id in ids {
        let v = c.recv(id, Duration::from_secs(30));
        assert!(
            v.get("result").is_some() || v["error"]["data"]["code"] == "E_DAEMON_GONE",
            "request {id}: {v}"
        );
    }
    let (code, stderr) = c.wait_exit(Duration::from_secs(30));
    assert_eq!(code, Some(1), "{stderr}");
}

#[test]
fn dfu1_after_recovery_status_and_fsck_print_no_unclean_warning() {
    let s = Served::new();
    assert!(s.json(&["--json", "new", "doc", "a"]).0);
    s.kill9();
    let out = s.rdy(&["status"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && !text.contains("did not close the store cleanly"),
        "{text}"
    );
    let (_, v) = s.json(&["--json", "status"]);
    assert_eq!(
        v["open_report"]["unclean_shutdown"], true,
        "the JSON still records what the open did"
    );
    let out = s.rdy(&["fsck"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("note: this daemon started after an unclean shutdown and recovered"),
        "{text}"
    );
    assert!(!text.contains("did not close the store cleanly"), "{text}");
}

#[test]
fn dfu1_a_store_held_by_no_daemon_is_refused_without_spawning_and_with_the_specific_fix() {
    let s = Served::new();
    let holder = Rdy::open(s.dir.path()).unwrap();
    let (ok, v) = s.json(&["--json", "status"]);
    assert!(!ok);
    assert_eq!(v["code"], E_DAEMON_START, "{v}");
    assert_eq!(
        v["fix"],
        "a --no-daemon rdy holds the store: close it, or drop --no-daemon"
    );
    assert!(v.get("log_tail").is_none(), "{v}");
    assert!(
        !s.run_dir().log_file().exists(),
        "no daemon was spawned to find the lock"
    );
    assert!(HELD_GRACE <= Duration::from_millis(250));
    drop(holder);
    assert!(
        s.json(&["--json", "status"]).0,
        "once the store is free, the daemon starts"
    );
}

/// The hang guard of a dfu1 test's waits: far past what either test takes alone.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// The thread that holds a store lock for a test (`hold_store_lock`).
struct Holder {
    client_returned: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<bool>,
}

impl Holder {
    /// Call once the client under test has returned. Waits until the lock is free and answers
    /// whether the holder saw its signal.
    fn release(self) -> bool {
        self.client_returned.store(true, Ordering::SeqCst);
        self.thread.join().unwrap()
    }
}

/// Holds `<project>/.rdy/store/lock`, as a draining daemon (or a `--no-daemon` rdy) would. The
/// lock is held on return. It goes `linger` after `signal` first answers true, so the hold counts
/// from the progress of the processes under test: a slow start cannot spend it. Without the
/// signal it goes when the client has returned (`Holder::release`), or at `HANG_GUARD`.
fn hold_store_lock(
    project: &std::path::Path,
    signal: impl Fn() -> bool + Send + 'static,
    linger: Duration,
) -> Holder {
    let lock = project.join(".rdy/store/lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock)
        .unwrap();
    f.lock().unwrap();
    let client_returned = Arc::new(AtomicBool::new(false));
    let returned = Arc::clone(&client_returned);
    let thread = std::thread::spawn(move || {
        let guard = Instant::now() + HANG_GUARD;
        let seen = loop {
            // read before the signal: what the client caused before it returned is still seen
            let over = returned.load(Ordering::SeqCst) || Instant::now() >= guard;
            if signal() {
                break true;
            }
            if over {
                break false;
            }
            // test-hygiene: allow wait the poll interval of a wait on the signal, under HANG_GUARD
            std::thread::sleep(Duration::from_millis(5));
        };
        if seen {
            // test-hygiene: allow wait the length of the hold under test, not a wait for work
            std::thread::sleep(linger);
        }
        // not left to the close: a lock that only the close drops may outlive it for a while
        f.unlock().unwrap();
        seen
    });
    Holder {
        client_returned,
        thread,
    }
}

#[test]
fn dfu1_a_store_held_while_a_daemon_pid_is_live_is_not_refused() {
    let s = Served::new();
    // the pid file names a live process (this one), so the held lock may be a daemon's: spawn,
    // let its open retry
    let run = s.run_dir();
    run.ensure().unwrap();
    rdy_store::fsutil::write_private_durable(
        &run.pid_file(),
        &rdy_daemon::sys::own_pid_record().unwrap(),
    )
    .unwrap();
    // the bare lock, as a draining daemon holds it: an open store's close seals and syncs, which
    // under load took past the new daemon's open retries, so the release came too late.
    // It is released once the spawned daemon says it is opening the store: a client that refuses
    // the held lock spawns none, and the open retries start no earlier than that line
    let log = run.log_file();
    let holder = hold_store_lock(
        s.dir.path(),
        move || {
            std::fs::read(&log)
                .is_ok_and(|b| String::from_utf8_lossy(&b).contains("rdy serve: opening store"))
        },
        Duration::ZERO,
    );
    let (ok, v) = s.json(&["--json", "status"]);
    let seen = holder.release();
    assert!(
        ok,
        "a live daemon pid means the holder may be draining: {v}\nspawned daemon seen opening the store: {seen}; daemon.log: {:#?}",
        log_tail_since(&run, 0, 20)
    );
    assert!(seen, "a daemon was spawned while the store was held");
}

#[test]
fn dfu1_a_store_held_by_a_predecessor_that_is_exiting_is_waited_for() {
    let dir = rdy_qa::daemon::short_tempdir();
    let run = RunDir::of_project(dir.path());
    let (spawn_old, _) = spawn_child_daemon(&rdy_qa::test_name!("dfu1_child"), &run, "0.1.0", &[]);
    let (spawn_new, count_new) =
        spawn_child_daemon(&rdy_qa::test_name!("dfu1_child"), &run, "0.2.0", &[]);
    let rt = Hosted::rt();
    rt.block_on(async {
        let old = connect_or_start(
            &run,
            client_opts(&run, "0.1.0", dir.path(), spawn_old.clone()),
        )
        .await
        .unwrap();
        // the old daemon is idle once it has dropped `old`'s connection: it ends the session
        // (`ConnEnd`) before it closes the stream, so EOF here means it has no session left
        let mut stream = old.into_stream();
        stream.shutdown().await.unwrap();
        let mut buf = [0u8; 64];
        tokio::time::timeout(HANG_GUARD, async {
            while stream.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        })
        .await
        .expect("the old daemon closes the connection");
        // the old daemon is replaced (it answers `exiting` and drops its socket) but its store
        // lock is still held for longer than HELD_GRACE after that: it removes its pid file just
        // before it answers, and the hold counts from there
        let pid_file = run.pid_file();
        assert!(pid_file.exists(), "the old daemon has its pid file");
        let holder = hold_store_lock(dir.path(), move || !pid_file.exists(), HELD_GRACE * 3);
        let connected = connect_or_start(
            &run,
            client_opts(&run, "0.2.0", dir.path(), spawn_new.clone()),
        )
        .await;
        let seen = holder.release();
        let mut new = connected.unwrap_or_else(|e| {
            panic!(
                "a draining predecessor is not a --no-daemon holder: {e}\nold daemon's pid file seen gone: {seen}; daemon.log: {:#?}",
                log_tail_since(&run, 0, 20)
            )
        });
        assert!(seen, "the old daemon left while the store was held");
        assert_eq!(new.version(), "0.2.0");
        assert_eq!(count_new.load(Ordering::SeqCst), 1);
        new.ctl("stop", json!({})).await.unwrap();
    });
}

#[test]
fn dfu1_start_errors_cite_only_this_starts_log_lines() {
    let dir = rdy_qa::daemon::short_tempdir();
    let run = RunDir::of_project(dir.path());
    std::fs::create_dir_all(run.path()).unwrap();
    std::fs::write(run.log_file(), "old 1\nold 2\n").unwrap();
    let from = std::fs::metadata(run.log_file()).unwrap().len();
    std::fs::write(run.log_file(), "old 1\nold 2\nnew 1\nnew 2\n").unwrap();
    assert_eq!(log_tail_since(&run, from, 20), vec!["new 1", "new 2"]);
    assert_eq!(log_tail_since(&run, from, 1), vec!["new 2"]);
    std::fs::write(run.log_file(), "rotated\n").unwrap();
    assert_eq!(
        log_tail_since(&run, from, 20),
        vec!["rotated"],
        "a shorter file is read from its start"
    );
}

#[test]
fn dfu1_connect_retries_back_off_from_one_millisecond() {
    let got: Vec<u64> = (0..9)
        .map(|a| connect_backoff(a).as_millis() as u64)
        .collect();
    assert_eq!(got, vec![1, 2, 4, 8, 16, 32, 50, 50, 50]);
}

#[test]
fn dfu1_fixing_a_broken_pack_sends_pack_changed() {
    const PACK_A: &str = "name: proj\nversion: '1'\nextends: rdy-standard\n";
    const PACK_BAD: &str = "name: proj\nversion: '1'\nextends: no-such-pack\n";
    let h = Hosted::new();
    let rt = Hosted::rt();
    rt.block_on(async {
        let mut a = h.client(None, None).await;
        std::fs::write(h.dir.path().join(".rdy/packs/proj.yaml"), PACK_A).unwrap();
        std::fs::write(h.dir.path().join(".rdy.yaml"), "pack: proj\n").unwrap();
        a.ctl("new_doc", json!({"path": "d1", "view": null}))
            .await
            .unwrap();
        assert!(a.take_notice().unwrap().starts_with("pack_changed"));
        std::fs::write(h.dir.path().join(".rdy/packs/proj.yaml"), PACK_BAD).unwrap();
        a.ctl("new_doc", json!({"path": "d2", "view": null}))
            .await
            .unwrap();
        assert!(a.take_notice().unwrap().starts_with("pack_error"));
        std::fs::write(h.dir.path().join(".rdy/packs/proj.yaml"), PACK_A).unwrap();
        a.ctl("new_doc", json!({"path": "d3", "view": null}))
            .await
            .unwrap();
        let n = a
            .take_notice()
            .expect("a notice when the pack is good again");
        assert!(n.starts_with("pack_changed"), "{n}");
        a.ctl("status", json!({})).await.unwrap();
        assert!(a.take_notice().is_none(), "once");
    });
}

/// df3 (F12, D-YMWEM): a relative `--project` under a path too long for `.rdy/run/rdy.sock`
/// starts its daemon on the short socket; the run dir keeps every other run file.
#[test]
fn msw15_a_relative_project_under_a_long_path_starts_its_daemon() {
    let base = rdy_qa::daemon::short_tempdir();
    let deep = base.path().join("d".repeat(100));
    let project = deep.join("p");
    std::fs::create_dir_all(&project).unwrap();
    drop(Rdy::init(&project, "rdy-standard").unwrap());
    let (_cfg, env) = rdy_qa::fixtures::human_env("human:qa");
    let rdy = |args: &[&str]| {
        rdy_qa::fixtures::rdy_command()
            .current_dir(&deep)
            .args(["--project", "p"])
            .args(args)
            .env_remove("RDY_ACTOR")
            .env_remove("RDY_RUN")
            .env_remove("RDY_NO_DAEMON")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .output()
            .unwrap()
    };
    let out = rdy(&["--json", "status"]);
    let stop = rdy(&["serve", "--stop"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let run = RunDir::of_project(&project);
    if cfg!(unix) {
        assert!(run.short_socket().is_some(), "{}", run.socket().display());
    }
    assert!(project.join(".rdy/run/daemon.log").exists());
    assert!(!project.join(".rdy/run/rdy.sock").exists());
    rdy_qa::daemon::wait_endpoint_gone(&run);
}
