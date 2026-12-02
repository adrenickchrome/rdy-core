//! r6409: `rdy push` exits non-zero when the hub refuses canon or a view, and exits zero when
//! every end is taken. The JSON and the text are what they were before; only the exit status is
//! new. The tests drive the real binary against the loopback hub of the sync tests.
#[allow(clippy::duplicate_mod)]
#[path = "../support/sync_hub.rs"]
mod sync_hub;

use serde_json::Value;
use sync_hub::*;

const REFUSAL: &str = r#"{"code":"E_HUB_REFUSED","message":"no space","fix":"free space on the hub","issues":[],"request_id":"req_00000000000000000000000009"}"#;

/// `rdy --json push <args>` as a raw run: its exit code and its stdout.
fn push(k: &Kit, args: &[&str]) -> (Option<i32>, Value, String) {
    let mut all = vec!["--json", "push"];
    all.extend_from_slice(args);
    let o = run(k, &all);
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let v = serde_json::from_str(out.trim()).unwrap_or(Value::Null);
    (o.status.code(), v, out)
}

#[test]
fn r6409_refused_canon_exits_non_zero() {
    let k = kit(&["a", "b"]);
    k.hub.fault(Fault::RefuseWrite(422, REFUSAL.into()));
    let (code, v, out) = push(&k, &[]);
    assert_eq!(v["canon"]["status"], "refused", "{out}");
    assert_eq!(code, Some(1), "{out}");
    // the text still prints its refusal line, and the exit is the same
    let o = run(&k, &["push"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("canon refused:"),
        "{o:?}"
    );
}

#[test]
fn r6409_refused_view_exits_non_zero() {
    let k = kit(&["a", "b"]);
    // the hub holds canon at the project's head, so only the view write is sent (the repo id is
    // read before the project's daemon starts)
    let tip = *k.proj.landings.last().unwrap();
    k.hub.set_canon(Some(tip), Some(k.proj.repo_id()));
    cli_ok(&k, &["new", "doc", "w", "--view", "work"]);
    k.hub.fault(Fault::RefuseWrite(422, REFUSAL.into()));
    let (code, v, out) = push(&k, &["--view", "work"]);
    assert_eq!(v["canon"]["status"], "up_to_date", "{out}");
    assert_eq!(v["views"][0]["end"]["status"], "refused", "{out}");
    assert_eq!(code, Some(1), "{out}");
}

#[test]
fn r6409_taken_push_exits_zero() {
    let k = kit(&["a", "b"]);
    let (code, v, out) = push(&k, &[]);
    assert_eq!(v["canon"]["status"], "taken", "{out}");
    assert_eq!(code, Some(0), "{out}");
}
