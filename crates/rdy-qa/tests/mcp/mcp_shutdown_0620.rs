//! r6210: the stdio server stops without waiting for its input. A session that ends while the
//! client still holds stdin open exits at once, with the serve result it ended on.
use rdy_qa::fixtures::{project, rdy_command};
use rdy_qa::mcp::DEADLINE;
use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::mpsc::channel;

/// Runs `rdy mcp --no-daemon` on a project whose store cannot open, keeping its stdin open
/// until the parent has seen the exit. Returns the exit code and the child's stderr.
fn end_with_input_open() -> (Option<i32>, String) {
    let (dir, _r) = project();
    // an unreadable FORMAT file: the store opens in `serve`, after stdin is wired up
    std::fs::write(dir.path().join(".rdy/store/FORMAT"), "junk\n").expect("break the store");
    let mut cmd = rdy_command();
    cmd.args(["mcp", "--no-daemon", "--project"])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child: Child = cmd.spawn().expect("spawn rdy mcp");
    let stdin = child.stdin.take().expect("stdin held open");
    let mut stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = channel();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let waiter = std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code());
        let _ = tx.send(());
        code
    });
    // the server completes while `stdin` is still open here; DEADLINE only stops a hung run
    if rx.recv_timeout(DEADLINE).is_err() {
        panic!("the server did not complete while its input was open");
    }
    drop(stdin);
    let code = waiter.join().expect("waiter");
    (code, reader.join().expect("reader"))
}

#[test]
fn r62010_stdio_shutdown_returns_while_input_is_open() {
    let (code, _) = end_with_input_open();
    assert_eq!(code, Some(1));
}

#[test]
fn r62010_shutdown_preserves_serve_error() {
    let (code, err) = end_with_input_open();
    assert_eq!(code, Some(1), "the exit code is the serve error's");
    assert!(err.contains("E_IO"), "the serve error is reported: {err}");
    assert!(err.contains("fix: check the project path"), "{err}");
}
