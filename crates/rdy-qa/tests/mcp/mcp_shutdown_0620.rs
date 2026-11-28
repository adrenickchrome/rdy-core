//! r6210: the stdio server stops without waiting for its input. A session that ends while the
//! client still holds stdin open exits at once, with the serve result it ended on.
use rdy_qa::fixtures::{project, rdy_command};
use rdy_qa::mcp::DEADLINE;
use std::io::{Read, Write};
use std::process::{Child, Stdio};
use std::sync::mpsc::channel;

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"qa","version":"0"}}}"#;

/// Runs `rdy mcp --no-daemon` on a valid project. The client closes its read end of stdout and
/// sends `initialize`: the line only reaches the server through its stdin reader, so the serve
/// ends on the failed reply exactly when that reader is running and blocked on the open pipe.
/// Returns the exit code and the child's stderr; the parent drops stdin only after it has seen
/// the exit, and the harness deadline only kills a hung child.
fn end_with_input_open() -> (Option<i32>, String) {
    let (dir, r) = project();
    drop(r); // the server opens the store itself
    let mut cmd = rdy_command();
    cmd.args(["mcp", "--no-daemon", "--project"])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child: Child = cmd.spawn().expect("spawn rdy mcp");
    let mut stdin = child.stdin.take().expect("stdin held open");
    drop(child.stdout.take()); // no reader: the server cannot write its reply
    let mut stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = channel();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let pid = child.id();
    let waiter = std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code());
        let _ = tx.send(());
        code
    });
    writeln!(stdin, "{INIT}").expect("send initialize");
    stdin.flush().expect("flush");
    // the server completes while `stdin` is still open here; DEADLINE only stops a hung run
    let done = rx.recv_timeout(DEADLINE).is_ok();
    if !done {
        rdy_qa::platform::kill_hard(pid);
    }
    let code = waiter.join().expect("waiter");
    drop(stdin);
    assert!(done, "the server did not complete while its input was open");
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
    assert!(err.contains("initialize response"), "{err}");
    assert!(err.contains("fix: check the project path"), "{err}");
}
