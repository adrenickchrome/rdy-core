//! The daemon area, lost-reply wording (0.61.0): a request that changes no project state says
//! so when its reply is lost, and a write keeps the words that say it may have committed.
use rdy_daemon::proxy::{InFlight, run_proxy};
use rdy_daemon::signing_agent::CallerAgent;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const READ_FIX: &str = "nothing was written; run the command again";
const WRITE_FIX: &str =
    "check rdy status; a write may or may not have committed; it is not retried";

fn call(id: u64, name: &str, args: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": name, "arguments": args}})
    .to_string()
}

fn fixes(lines: &[String]) -> Vec<(u64, String)> {
    lines
        .iter()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (
                v["id"].as_u64().unwrap(),
                v["error"]["data"]["fix"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Each unanswered request is worded by its own effect, in send order.
#[test]
fn r6110_qa_in_flight_requests_carry_their_own_effect() {
    let mut f = InFlight::new();
    f.sent(call(1, "rdy_status_unknown", json!({})).as_bytes());
    f.sent(call(2, "rdy_log", json!({})).as_bytes());
    f.sent(call(3, "rdy_plan", json!({"answers": [{"x": 1}]})).as_bytes());
    f.sent(call(4, "rdy_view", json!({"op": "list"})).as_bytes());
    assert_eq!(
        fixes(&f.gone_lines()),
        vec![
            (1, WRITE_FIX.to_string()),
            (2, READ_FIX.to_string()),
            (3, WRITE_FIX.to_string()),
            (4, READ_FIX.to_string()),
        ]
    );
    assert!(!f.all_read());
    f.answered(br#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
    f.answered(br#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
    assert!(f.all_read());
}

/// Through the proxy: the daemon closes under a read call; the host gets the read words and the
/// request reached the daemon once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r6110_qa_a_lost_read_is_answered_as_a_read() {
    let (client_end, host_end) = tokio::io::duplex(1 << 16);
    let (input, proxy_in) = tokio::io::duplex(1 << 16);
    let (proxy_out, mut output) = tokio::io::duplex(1 << 16);
    let proxy = tokio::spawn(run_proxy(
        proxy_in,
        proxy_out,
        client_end,
        Arc::new(CallerAgent::from_env()),
    ));
    let mut input = input;
    input
        .write_all((call(7, "rdy_search", json!({"query": "x"})) + "\n").as_bytes())
        .await
        .unwrap();
    let mut host = BufReader::new(host_end);
    let mut seen = String::new();
    host.read_line(&mut seen).await.unwrap();
    assert!(seen.contains("rdy_search"), "{seen}");
    drop(host);
    assert_eq!(proxy.await.unwrap(), 1);
    let mut out = String::new();
    output.read_to_string(&mut out).await.unwrap();
    let lines: Vec<String> = out.lines().map(str::to_string).collect();
    assert_eq!(fixes(&lines), vec![(7, READ_FIX.to_string())]);
    drop(input);
}
