//! df3 (D-YMWEM): a project keeps its own daemon however its directory reaches it: a stale record,
//! a copy, a restore and a deleted project. The socket path's own rules are Unix only
//! (`daemon_short_socket_unix`).
use rdy_daemon::{Attempt, Hello, PROTO_VERSION, Proto, RunDir, connect};
use rdy_engine::Rdy;
use rdy_qa::daemon::{
    dead_endpoint, endpoint_live, human_command, remove_dir_all_retrying, short_tempdir,
    wait_endpoint_gone,
};
use std::path::{Path, PathBuf};
use std::process::Output;

/// The demo's case: a sandbox or CI workspace path, nested, one component more.
pub(crate) fn long_project(base: &Path) -> PathBuf {
    let project = base
        .join("a-long-directory-name-like-a-sandbox-or-ci-workspace")
        .join("nested")
        .join("project")
        .join("checkout-01");
    std::fs::create_dir_all(&project).unwrap();
    drop(Rdy::init(&project, "rdy-standard").unwrap());
    #[cfg(unix)]
    {
        let canonical = std::fs::canonicalize(&project).unwrap();
        let long = canonical.join(".rdy/run/rdy.sock");
        assert!(
            long.as_os_str().len() > rdy_daemon::MAX_SOCKET_PATH,
            "the case needs a socket path over the limit: {}",
            long.display()
        );
    }
    project
}

/// Runs `rdy serve --stop` for `project` when dropped, so a failed assertion leaves no daemon.
pub(crate) struct StopOnDrop<'a>(pub(crate) &'a Path);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        let _ = human_command(self.0, &[], &["serve", "--stop"]).output();
    }
}

pub(crate) fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The pid the project's daemon reports to `ping`.
pub(crate) fn ping_pid(project: &Path) -> u64 {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let hello = Hello {
            mcp_tools: None,
            rdy: PROTO_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            build: rdy_daemon::BUILD.to_string(),
            proto: Proto::Ctl,
            cwd: project.into(),
            project: RunDir::of_project(project).project_id().unwrap(),
        };
        let Attempt::Ready(mut c) = connect(&RunDir::of_project(project), &hello).await else {
            panic!(
                "no daemon answers on {}",
                RunDir::of_project(project).socket().display()
            )
        };
        let pid = c.ctl("ping", serde_json::json!({})).await.unwrap()["pid"]
            .as_u64()
            .unwrap();
        c.close();
        pid
    })
}

/// How many daemons started for `project`: the "opening store" lines of its daemon.log.
fn starts(project: &Path) -> usize {
    std::fs::read_to_string(project.join(".rdy/run/daemon.log"))
        .unwrap_or_default()
        .matches("opening store")
        .count()
}

/// Starts the daemon through `first`, then checks that `status` through `second` reaches the same
/// daemon (same pid) with no second spawn, and stops it.
pub(crate) fn one_daemon_through(project: &Path, first: &Path, second: &Path) {
    let before = starts(project);
    ok(&human_command(first, &[], &["--json", "status"])
        .output()
        .unwrap());
    let pid = ping_pid(first);
    ok(&human_command(second, &[], &["--json", "status"])
        .output()
        .unwrap());
    assert_eq!(
        ping_pid(second),
        pid,
        "{} reached another daemon than {}",
        second.display(),
        first.display()
    );
    assert_eq!(starts(project), before + 1, "a second daemon was spawned");
    let record = project.join(".rdy/run/daemon.sock");
    assert!(record.exists(), "the daemon records its socket");
    ok(&human_command(second, &[], &["serve", "--stop"])
        .output()
        .unwrap());
    assert!(!record.exists(), "a clean exit removes the record");
}

/// Fix round 1 (ruling 2): a record that names a socket nobody answers on is stale: the client
/// computes its own socket, starts a daemon, and that daemon rewrites the record.
#[test]
fn df3_a_stale_socket_record_is_recomputed_and_rewritten() {
    let base = short_tempdir();
    let project = base.path().join("p");
    std::fs::create_dir(&project).unwrap();
    drop(Rdy::init(&project, "rdy-standard").unwrap());
    let _stop = StopOnDrop(&project);
    let run = RunDir::of_project(&project);
    run.ensure().unwrap();
    let dead = dead_endpoint(base.path());
    let id = run.project_id().unwrap();
    rdy_store::fsutil::write_private_durable(
        &run.socket_record(),
        format!("{}\n{id}\n", dead.display()).as_bytes(),
    )
    .unwrap();
    ok(&human_command(&project, &[], &["--json", "status"])
        .output()
        .unwrap());
    assert_eq!(
        std::fs::read_to_string(run.socket_record()).unwrap(),
        format!("{}\n{id}\n", run.socket().display()),
        "the new daemon rewrites the record"
    );
    assert_eq!(run.recorded_socket(), Some(run.socket()));
    ping_pid(&project);
    ok(&human_command(&project, &[], &["serve", "--stop"])
        .output()
        .unwrap());
    assert!(!run.socket_record().exists());
}

/// A person's copy of a project: `cp -R` on Unix, where it may complain about the socket file. On
/// Windows, what the running daemon holds stays behind, and the run files stay private to the
/// account, as a copy made by that account can.
#[cfg(unix)]
fn copy_project(from: &Path, to: &Path) -> bool {
    std::process::Command::new("cp")
        .arg("-R")
        .arg(from)
        .arg(to)
        .output()
        .unwrap()
        .status
        .success()
}
#[cfg(windows)]
pub(crate) fn copy_project(from: &Path, to: &Path) -> bool {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_project(&src, &dst);
        } else if let Ok(bytes) = std::fs::read(&src) {
            if from.ends_with(".rdy/run") {
                rdy_store::fsutil::write_private_durable(&dst, &bytes).unwrap();
            } else {
                std::fs::write(&dst, bytes).unwrap();
            }
        }
    }
    true
}

/// Whether `rdy ls --scope work` in `project` lists the folder `path` (`--no-daemon` with
/// `direct`).
fn work_lists(project: &Path, path: &str, direct: bool) -> bool {
    let mut args = vec!["--json", "ls", "--scope", "work"];
    if direct {
        args.insert(0, "--no-daemon");
    }
    let out = human_command(project, &[], &args).output().unwrap();
    ok(&out);
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    let path = path.trim_start_matches('/');
    entries.iter().any(|e| e["path"] == path)
}

/// Fix round 2 (ruling task-3-round1), the reviewer's probe: the original's daemon is live, and
/// a copy made with `cp -R` carries its `.rdy/run/daemon.sock`, which names the original's
/// socket. The copy's first write lands in the copy, and the original is untouched. The record
/// names the original's `.rdy` (`dev:ino`), so the copy never follows it, also while its own
/// daemon has the store and has not bound yet. Ten fresh copies.
#[test]
fn df3_a_copied_project_never_talks_to_the_originals_daemon() {
    let base = short_tempdir();
    let original = base.path().join("orig");
    std::fs::create_dir(&original).unwrap();
    drop(Rdy::init(&original, "rdy-standard").unwrap());
    let _stop = StopOnDrop(&original);
    ok(&human_command(&original, &[], &["new", "folder", "/orig"])
        .output()
        .unwrap());
    let pid = ping_pid(&original);
    assert!(RunDir::of_project(&original).socket_record().exists());
    assert!(work_lists(&original, "/orig", false));
    for n in 1..=10 {
        let copy = base.path().join(format!("c{n}"));
        // cp may complain about the socket file; the record must reach the copy
        let _ = copy_project(&original, &copy);
        assert!(
            copy.join(".rdy/run/daemon.sock").exists(),
            "the copy carries the original's record"
        );
        let _stop_copy = StopOnDrop(&copy);
        let folder = format!("/only-c{n}");
        ok(&human_command(&copy, &[], &["new", "folder", &folder])
            .output()
            .unwrap());
        assert_ne!(
            ping_pid(&copy),
            pid,
            "copy {n} reached the original's daemon"
        );
        ok(&human_command(&copy, &[], &["serve", "--stop"])
            .output()
            .unwrap());
        assert!(
            work_lists(&copy, &folder, true),
            "copy {n}'s write is not in the copy"
        );
        assert!(
            !work_lists(&original, &folder, false),
            "copy {n}'s write landed in the original"
        );
        assert_eq!(ping_pid(&original), pid, "the original's daemon changed");
    }
    ok(&human_command(&original, &[], &["serve", "--stop"])
        .output()
        .unwrap());
}

/// Ends process `pid` when dropped, so a failed assertion leaves no orphan daemon.
pub(crate) struct KillOnDrop(pub(crate) u32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if rdy_daemon::process_alive(self.0) {
            rdy_qa::platform::kill_hard(self.0);
        }
    }
}

/// A person moves a project away, whole. Windows refuses to rename a directory with an open file
/// below it (code 5, however the file is shared), so a move there is what `Move-Item` then does: a
/// copy and a delete.
fn move_project_away(project: &Path, away: &Path) {
    if cfg!(windows) {
        assert!(copy_project(project, away), "the copy failed");
        std::fs::remove_dir_all(project).unwrap();
    } else {
        std::fs::rename(project, away).unwrap();
    }
}

/// Final ruling (c) + (a), the reviewer's probe: a long-path project (on Unix its socket is the
/// short one in `/tmp/rdy-<uid>`) is moved away, copied back and the old copy removed, while its
/// daemon lives. That daemon's `.rdy` is gone, so the restored project's `status` makes it refuse
/// (stopping) and exit; the client retries once and starts the restored project's own daemon
/// within its start poll. The old process exits.
#[test]
fn df3_a_restored_project_replaces_its_old_daemon() {
    let base = short_tempdir();
    if cfg!(windows) {
        // Windows keeps a deleted file pending while the live daemon holds it, so the copy back
        // waits for the old daemon to end (see `restore_after_join`).
        restore_after_join(base.path());
        return;
    }
    let project = long_project(base.path());
    let _stop = StopOnDrop(&project);
    ok(&human_command(&project, &[], &["--json", "status"])
        .output()
        .unwrap());
    let old = ping_pid(&project) as u32;
    let _kill = KillOnDrop(old);
    let away = base.path().join("away");
    move_project_away(&project, &away);
    assert!(copy_project(&away, &project), "the copy back failed");
    std::fs::remove_dir_all(&away).unwrap();
    ok(&human_command(&project, &[], &["--json", "status"])
        .output()
        .unwrap());
    let new = ping_pid(&project) as u32;
    assert_ne!(new, old, "the restored project reached its old daemon");
    // the old daemon drains (no connections) and exits; bounded, polled
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while rdy_daemon::process_alive(old) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        !rdy_daemon::process_alive(old),
        "the old daemon {old} lives on"
    );
    ok(&human_command(&project, &[], &["serve", "--stop"])
        .output()
        .unwrap());
}

/// A foreground daemon that is stopped and joined when this drops, so a failed assertion before
/// the explicit [`Self::join`] leaves no serving thread behind. `join` disarms it.
struct RunGuard(Option<rdy_daemon::ServeRun>);

impl RunGuard {
    fn handle(&self) -> rdy_daemon::DaemonHandle {
        self.0.as_ref().expect("not joined").handle()
    }

    fn join(&mut self) -> rdy_daemon::ExitReason {
        self.0.take().expect("not joined").wait().unwrap()
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Some(run) = self.0.take() {
            run.handle().stop();
            let _ = run.wait();
        }
    }
}

/// The Windows order of a restore: the old daemon runs in the foreground, the project is copied
/// away with its stale endpoint record and removed, the old daemon is joined on its project-gone
/// exit, and only then is the project copied back to its own path. The release CLI starts and
/// queries its own daemon there. No wait polls: the join is the signal that the old handles closed.
fn restore_after_join(base: &Path) {
    let project = long_project(base);
    ok(
        &human_command(&project, &[], &["--no-daemon", "new", "folder", "/kept"])
            .output()
            .unwrap(),
    );
    let mut run = RunGuard(Some(
        rdy_daemon::start(rdy_daemon::ServeOptions {
            project: project.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            detach: false,
            idle_timeout: None,
            human_actor: None,
            site_lan_override: None,
        })
        .unwrap(),
    ));
    let endpoint = RunDir::of_project(&project);
    assert!(endpoint_live(&endpoint), "the old daemon answers");
    let away = base.join("away");
    assert!(copy_project(&project, &away), "the copy away failed");
    assert!(
        away.join(".rdy/run/daemon.sock").exists(),
        "the copy carries the stale endpoint record"
    );
    std::fs::remove_dir_all(&project).unwrap();
    assert!(run.handle().check_project(), "the project is gone");
    assert_eq!(run.join(), rdy_daemon::ExitReason::ProjectGone);
    assert!(
        !endpoint_live(&endpoint),
        "the old endpoint answers after the join"
    );
    assert!(copy_project(&away, &project), "the copy back failed");
    std::fs::remove_dir_all(&away).unwrap();
    let _stop = StopOnDrop(&project);
    ok(&human_command(&project, &[], &["--json", "status"])
        .output()
        .unwrap());
    assert!(
        endpoint_live(&RunDir::of_project(&project)),
        "the restored project has no live endpoint"
    );
    assert!(
        work_lists(&project, "/kept", false),
        "the restored data is not read"
    );
    ok(&human_command(&project, &[], &["serve", "--stop"])
        .output()
        .unwrap());
}

/// The Windows restore order (join the removed fixture's daemon before the copy back) holds on
/// every platform: no polling wait stands between the remove and the restore.
#[test]
fn r613_windows_restore_waits_for_project_gone() {
    let base = short_tempdir();
    restore_after_join(base.path());
}

/// A person deletes a project while its real daemon lives. The delete succeeds, whatever the daemon
/// holds, and no client comes: the daemon's own idle tick finds the project gone, and it ends.
#[test]
fn wx25c_deleting_a_project_stops_its_daemon() {
    let base = short_tempdir();
    let project = long_project(base.path());
    let _stop = StopOnDrop(&project);
    ok(&human_command(&project, &[], &["--json", "status"])
        .output()
        .unwrap());
    let daemon = ping_pid(&project) as u32;
    let _kill = KillOnDrop(daemon);
    let endpoint = RunDir::of_project(&project);
    std::fs::remove_dir_all(&project).unwrap();
    assert!(!project.exists());
    // a bound on the wait, for a failure message: never a measure
    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while rdy_daemon::process_alive(daemon) {
        assert!(
            std::time::Instant::now() < until,
            "the daemon {daemon} lives on"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    wait_endpoint_gone(&endpoint);
}

/// A person deletes a project while its real daemon serves, and the daemon's project check opens
/// the reservation between the delete's listing of `.rdy/run` and its `rmdir`. The open makes no
/// name there, so the delete finishes. Channels at the open force that order, with no sleep: the
/// check stops before the open, the delete removes what it listed, the open runs, and the check
/// stays held after it until the delete's `rmdir` has answered.
#[test]
fn r700h_live_delete_does_not_recreate_reservation() {
    use rdy_store::start_lock::{RESERVATION_FILE, reservation_seam};
    let base = short_tempdir();
    let (run, project, endpoint) = served_long(base.path());
    let mut daemon = RunGuard(Some(run));
    let rdy = project.join(".rdy");
    let run_dir = endpoint.path().to_path_buf();
    // as a completed detached start leaves it: empty
    std::fs::write(run_dir.join(RESERVATION_FILE), b"").unwrap();
    let mut seam = reservation_seam::set(&rdy).unwrap();
    // the daemon lives: its store lock goes first, and a project check finds the project gone
    std::fs::remove_file(rdy.join("store").join("lock")).unwrap();
    let handle = daemon.0.as_ref().expect("served").handle();
    let checking = std::thread::spawn(move || handle.check_project());
    // whichever real check comes first stands before the open, holding the start lock
    seam.wait_arrived();
    let listed: Vec<PathBuf> = std::fs::read_dir(&run_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    for name in [RESERVATION_FILE, "start.lock"] {
        assert!(
            listed.contains(&run_dir.join(name)),
            "{name} is not in {listed:?}"
        );
    }
    for path in &listed {
        if std::fs::symlink_metadata(path).unwrap().is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    seam.release_open();
    let rmdir = std::fs::remove_dir(&run_dir);
    let left: Vec<PathBuf> = std::fs::read_dir(&run_dir)
        .map(|d| d.map(|e| e.unwrap().path()).collect())
        .unwrap_or_default();
    assert!(
        rmdir.is_ok(),
        "the check made a name in .rdy/run after the delete listed it: {rmdir:?}, left {left:?}"
    );
    std::fs::remove_dir_all(&project).unwrap();
    assert!(!project.exists());
    drop(seam);
    assert!(checking.join().unwrap(), "the project is gone");
    assert_eq!(daemon.join(), rdy_daemon::ExitReason::ProjectGone);
    wait_endpoint_gone(&endpoint);
}

/// D-6JZ5V: on every platform the project check stops a daemon whose store or its lock file is
/// gone, though `.rdy` stands. The check is the existing one (`check_project` is what the idle tick
/// calls), with no timer of its own.
#[test]
fn wx25c_a_store_gone_under_a_standing_rdy_dir_stops_the_daemon() {
    let dir = short_tempdir();
    drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
    let run = rdy_daemon::start(rdy_daemon::ServeOptions {
        project: dir.path().to_path_buf(),
        version: env!("CARGO_PKG_VERSION").into(),
        detach: false,
        idle_timeout: None,
        human_actor: None,
        site_lan_override: None,
    })
    .unwrap();
    assert!(!run.handle().check_project(), "its store stands");
    std::fs::remove_dir_all(dir.path().join(".rdy").join("store")).unwrap();
    assert!(dir.path().join(".rdy").is_dir());
    assert!(run.handle().check_project());
    assert_eq!(run.wait().unwrap(), rdy_daemon::ExitReason::ProjectGone);
}

/// Final ruling (c): a daemon whose project is deleted exits on its next idle tick (driven
/// through the test hook, no sleep) and removes the short socket it bound.
#[test]
fn df3_a_daemon_exits_when_its_project_is_deleted() {
    let base = short_tempdir();
    let project = long_project(base.path());
    let run = rdy_daemon::start(rdy_daemon::ServeOptions {
        project: project.clone(),
        version: "t".into(),
        detach: false,
        idle_timeout: None,
        human_actor: None,
        site_lan_override: None,
    })
    .unwrap();
    let sock = run.handle().socket();
    #[cfg(unix)]
    assert!(sock.starts_with("/tmp"), "{}", sock.display());
    let endpoint = RunDir::of_project(&project);
    assert_eq!(endpoint.socket(), sock);
    assert!(endpoint_live(&endpoint));
    std::fs::remove_dir_all(&project).unwrap();
    run.handle().tick();
    assert_eq!(run.wait().unwrap(), rdy_daemon::ExitReason::ProjectGone);
    wait_endpoint_gone(&endpoint);
}

/// D-122E5 with df3: a project check that runs while the project is being deleted makes nothing in
/// it, so the delete finishes. The delete is stopped part way, where the gate saw the race: the
/// store and the start lock gone, `.rdy/run` still standing. The check sees the store gone, finds
/// no start lock to take, and keeps its files until the drain ends instead of making one.
#[test]
fn df3_a_project_check_during_a_delete_makes_nothing_in_the_project() {
    // the start lock gone, `.rdy/run` standing: no start lock is made
    let base = short_tempdir();
    let (run, project, endpoint) = served_long(base.path());
    std::fs::remove_dir_all(project.join(".rdy/store")).unwrap();
    std::fs::remove_file(endpoint.start_lock()).unwrap();
    assert!(endpoint.path().is_dir());
    assert!(run.handle().check_project(), "its store is gone");
    assert!(
        !endpoint.start_lock().exists(),
        "the check made a start lock in a project being deleted"
    );
    // the daemon drains meanwhile and deletes its own run files: on Windows a file whose
    // delete is pending refuses the open of this delete for a moment
    remove_dir_all_retrying(&project);
    assert_eq!(run.wait().unwrap(), rdy_daemon::ExitReason::ProjectGone);
    wait_endpoint_gone(&endpoint);

    // `.rdy/run` gone too: no run directory is made
    let base = short_tempdir();
    let (run, project, endpoint) = served_long(base.path());
    std::fs::remove_dir_all(project.join(".rdy/store")).unwrap();
    std::fs::remove_dir_all(endpoint.path()).unwrap();
    assert!(run.handle().check_project(), "its store is gone");
    assert!(
        !endpoint.path().exists(),
        "the check made a run directory in a project being deleted"
    );
    // the daemon drains meanwhile and deletes its own run files: on Windows a file whose
    // delete is pending refuses the open of this delete for a moment
    remove_dir_all_retrying(&project);
    assert_eq!(run.wait().unwrap(), rdy_daemon::ExitReason::ProjectGone);
    wait_endpoint_gone(&endpoint);
}

/// D-122E5 with df3: the record the reconcile after `ready` writes (D-77GYQ) makes nothing in a
/// project being deleted, so the delete finishes. The write is held before it makes its file (a
/// test hook, no sleep) while the delete goes part way, then let go. Two orders: the run
/// directory first, its start lock gone (the order the gate's macOS delete took), and the store
/// first.
#[test]
fn df3_the_reconcile_record_makes_nothing_in_a_project_being_deleted() {
    for run_first in [true, false] {
        let base = short_tempdir();
        let project = long_project(base.path());
        let (reached, release) = rdy_engine::transition_cache::hold_record_write(&project);
        let run = rdy_daemon::start(rdy_daemon::ServeOptions {
            project: project.clone(),
            version: "t".into(),
            detach: false,
            idle_timeout: None,
            human_actor: None,
            site_lan_override: None,
        })
        .unwrap();
        let endpoint = RunDir::of_project(&project);
        reached
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the reconcile after ready writes its record");
        if run_first {
            std::fs::remove_file(endpoint.start_lock()).unwrap();
        } else {
            std::fs::remove_dir_all(project.join(".rdy/store")).unwrap();
        }
        release.send(()).unwrap();
        // the writer serves in order: this read ends after the reconcile (an error only when
        // the writer ended, which it does after the reconcile too)
        let _ = run
            .shared()
            .writer
            .read(Box::new(|_| Ok(serde_json::Value::Null)));
        // the start made the record's file, empty: the held write wrote nothing into it and
        // made no other name
        let record = endpoint.path().join("transition-baseline.json");
        let mut made: Vec<String> = std::fs::read_dir(endpoint.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("transition-baseline") && n != "transition-baseline.json")
            .collect();
        if std::fs::read(&record).is_ok_and(|b| !b.is_empty()) {
            made.push("a written record".into());
        }
        assert!(
            made.is_empty(),
            "the record was made in a project being deleted ({}): {made:?}",
            if run_first {
                "run first"
            } else {
                "store first"
            }
        );
        // the daemon may drain meanwhile and delete its own run files: on Windows a file whose
        // delete is pending refuses the open of this delete for a moment
        remove_dir_all_retrying(&project);
        run.handle().tick();
        assert_eq!(run.wait().unwrap(), rdy_daemon::ExitReason::ProjectGone);
        wait_endpoint_gone(&endpoint);
    }
}

/// D-122E5 with df3: the record write of the reconcile after `ready` (D-77GYQ) makes no entry in
/// the run directory that a recursive delete listed before it. A recursive delete lists
/// `.rdy/run`, removes what it listed, then removes the directory: a name made after the listing
/// stops that last step ("Directory not empty"). The write is held (a test hook, no sleep) while
/// the delete lists, then let go and waited for, before the delete removes what it listed. Every
/// check before the write passes then, as it does part way through a real delete.
#[test]
fn df3_the_record_write_makes_no_name_a_delete_did_not_list() {
    let base = short_tempdir();
    let project = long_project(base.path());
    let (reached, release) = rdy_engine::transition_cache::hold_record_write(&project);
    let run = rdy_daemon::start(rdy_daemon::ServeOptions {
        project: project.clone(),
        version: "t".into(),
        detach: false,
        idle_timeout: None,
        human_actor: None,
        site_lan_override: None,
    })
    .unwrap();
    let endpoint = RunDir::of_project(&project);
    reached
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("the reconcile after ready writes its record");
    let names = |dir: &Path| -> std::collections::BTreeSet<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    // the delete lists the run directory
    let listed = names(endpoint.path());
    release.send(()).unwrap();
    // the writer serves in order: this read ends after the reconcile and its record write
    run.shared()
        .writer
        .read(Box::new(|_| Ok(serde_json::Value::Null)))
        .unwrap();
    let after = names(endpoint.path());
    let made: Vec<&String> = after.difference(&listed).collect();
    assert!(
        made.is_empty(),
        "the record write made a name the delete did not list: {made:?} (listed {listed:?})"
    );
    // the delete removes what it listed, then the directory (Unix: a name removed while a
    // process holds it open is gone at once)
    #[cfg(unix)]
    {
        for n in &listed {
            std::fs::remove_file(endpoint.path().join(n)).unwrap();
        }
        std::fs::remove_dir(endpoint.path()).unwrap_or_else(|e| {
            panic!(
                "the run directory: {e}; it holds {:?}",
                names(endpoint.path())
            )
        });
    }
    remove_dir_all_retrying(&project);
    run.handle().tick();
    assert_eq!(run.wait().unwrap(), rdy_daemon::ExitReason::ProjectGone);
    wait_endpoint_gone(&endpoint);
}

/// D-122E5 with df3: a daemon's start makes the record's file (D-77GYQ), empty, beside its start
/// lock, before it serves: a foreground start (its record write held, a test hook) and a start a
/// client launched.
#[test]
fn df3_a_daemon_start_makes_the_record_file_with_its_start_lock() {
    let base = short_tempdir();
    let project = long_project(base.path());
    let endpoint = RunDir::of_project(&project);
    let record = endpoint.path().join("transition-baseline.json");
    assert!(!record.exists(), "the init left a record file");
    let (reached, release) = rdy_engine::transition_cache::hold_record_write(&project);
    let run = rdy_daemon::start(rdy_daemon::ServeOptions {
        project: project.clone(),
        version: "t".into(),
        detach: false,
        idle_timeout: None,
        human_actor: None,
        site_lan_override: None,
    })
    .unwrap();
    reached
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("the reconcile after ready writes its record");
    assert!(endpoint.start_lock().is_file(), "the start lock");
    assert_eq!(
        std::fs::read(&record).expect("the start made the record's file"),
        b"",
        "the start's record file is empty"
    );
    drop(release);
    run.handle().stop();
    run.wait().unwrap();

    // a start a client launched
    let base = short_tempdir();
    let project = long_project(base.path());
    let record = RunDir::of_project(&project)
        .path()
        .join("transition-baseline.json");
    let _stop = StopOnDrop(&project);
    ok(&human_command(&project, &[], &["--json", "status"])
        .output()
        .unwrap());
    assert!(record.is_file(), "the launched daemon made no record file");
    ok(&human_command(&project, &[], &["serve", "--stop"])
        .output()
        .unwrap());
}

/// A foreground daemon of a [`long_project`] under `base`, its project, and its run directory.
fn served_long(base: &Path) -> (rdy_daemon::ServeRun, PathBuf, RunDir) {
    let project = long_project(base);
    let run = rdy_daemon::start(rdy_daemon::ServeOptions {
        project: project.clone(),
        version: "t".into(),
        detach: false,
        idle_timeout: None,
        human_actor: None,
        site_lan_override: None,
    })
    .unwrap();
    let endpoint = RunDir::of_project(&project);
    assert!(endpoint_live(&endpoint));
    (run, project, endpoint)
}

/// A failure before the explicit join still stops and joins the foreground daemon: the guard's
/// drop runs the stop and the join, so the endpoint is gone once the failure has unwound.
#[test]
fn r6209_short_socket_cleanup_precedes_join() {
    let base = short_tempdir();
    let project = long_project(base.path());
    let endpoint = RunDir::of_project(&project);
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let run = RunGuard(Some(
            rdy_daemon::start(rdy_daemon::ServeOptions {
                project: project.clone(),
                version: "t".into(),
                detach: false,
                idle_timeout: None,
                human_actor: None,
                site_lan_override: None,
            })
            .unwrap(),
        ));
        assert!(endpoint_live(&endpoint), "the daemon answers");
        let _ = &run;
        panic!("a failure before the join");
    }));
    assert!(failed.is_err());
    assert!(
        !endpoint_live(&endpoint),
        "the daemon was joined by its guard"
    );
}

/// r6904: the record's file a daemon's start made stays after the daemon stops, and
/// direct processes keep the record in it, in place. While the daemon serves, a direct open is
/// refused and makes no name; after it stops, the second direct process's first batch reuses
/// the open-move tables, and each first batch logs what the full reconcile gives. No process
/// makes a name in `.rdy/run`.
#[test]
fn r6904_direct_batches_keep_a_valid_baseline() {
    use rdy_engine::transition_cache::{
        FirstBatchPath, first_batch_for_tests, record_bytes_for_tests, watch_first_batch_for_tests,
    };
    use rdy_engine::{Session, WriteRequest};
    let base = short_tempdir();
    let project = long_project(base.path());
    let run_dir = project.join(".rdy/run");
    let names = || -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(&run_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    };
    let run = rdy_daemon::start(rdy_daemon::ServeOptions {
        project: project.clone(),
        version: "t".into(),
        detach: false,
        idle_timeout: None,
        human_actor: None,
        site_lan_override: None,
    })
    .unwrap();
    let serving = names();
    let e = Rdy::open(&project)
        .err()
        .expect("a direct open while the daemon serves");
    assert_eq!(e.code, rdy_engine::E_LOCKED, "{e:?}");
    assert_eq!(names(), serving, "the refused open made a name");
    run.handle().stop();
    run.wait().unwrap();
    let record = run_dir.join("transition-baseline.json");
    assert!(record.is_file(), "the record's file went with the daemon");
    let before = names();
    let id = || rdy_store::fileid::FileId::lstat(&record).unwrap();
    let file = id();
    for process in ["first", "second"] {
        let mut r = Rdy::open(&project).unwrap();
        watch_first_batch_for_tests(r.root(), true);
        r.write(
            &Session::human("human:w".into(), rdy_model::Role::Writer).unwrap(),
            WriteRequest {
                view: "w".into(),
                ops: serde_json::from_value(serde_json::json!([
                    {"op": "create", "type": "doc", "fields": {"title": process, "doc_type": "page"}}
                ]))
                .unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .unwrap();
        let rep = first_batch_for_tests(r.root()).expect("the first batch");
        r.close().unwrap();
        let (mut logged, mut full) = (rep.logged, rep.full.expect("the shadow reconcile"));
        (logged.at_ms, full.at_ms) = (0, 0);
        assert_eq!(logged, full, "{process}: {:?}", rep.path);
        if process == "second" {
            assert_eq!(rep.path, FirstBatchPath::Reused, "{process}");
        }
        assert_eq!(names(), before, "{process}: a name was made");
        assert!(
            record_bytes_for_tests(&project).is_some_and(|b| !b.is_empty()),
            "{process}: no record kept"
        );
        assert_eq!(id(), file, "{process}: the record is another file");
    }
}
