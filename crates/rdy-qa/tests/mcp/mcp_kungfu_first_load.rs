//! r6411 (Ruling O6, branch A; D-FPHWP, D-Y18E1): an instructions load checks only the values of
//! the rulesets its reply delivers. A held value of a ruleset the reply does not deliver is
//! neither counted nor warned; the agent keeps showing every value it holds.
use rdy_qa::instructions::World;
use rdy_qa::mcp::{KungfuValues, McpClient, Reply, derived_value};
use serde_json::{Value, json};

fn body(r: Reply) -> Value {
    match r {
        Reply::Ok(v) | Reply::ToolError(v) => v,
        Reply::RpcError(e) => panic!("a protocol error: {e}"),
    }
}

fn kungfu_warnings(v: &Value) -> Vec<Value> {
    v["warnings"]
        .as_array()
        .map(|all| {
            all.iter()
                .filter(|w| w["code"] == "W_KUNGFU")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn r6411_held_value_for_an_undelivered_ruleset_is_no_miss() {
    let w = World::new();
    let pd = w.project();
    let env = w.env();
    let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut c = McpClient::start_with_env(pd.path(), &pairs).raw();
    let r = c.call(
        "rdy_session",
        json!({"actor": "agent:tut", "run": "r1", "role": "writer"}),
    );
    assert!(r.is_ok(), "{r:?}");

    let mut held = KungfuValues::default();
    // (1) the first load, with no value to show
    let args = json!({});
    let v = body(c.call("rdy_instructions", args.clone()));
    held.learn_call(&args, &v);
    // (2) one ruleset, with every value held so far
    let args = json!({"load": ["rdy:write"], "kungfu": held.values()});
    let v = body(c.call("rdy_instructions", args.clone()));
    assert!(kungfu_warnings(&v).is_empty(), "{v}");
    held.learn_call(&args, &v);
    // (3) and (4): each new ruleset, with every value held so far
    for handle in ["rdy:approvals", "rdy:after-write"] {
        let args = json!({"load": [handle], "kungfu": held.values()});
        let v = body(c.call("rdy_instructions", args.clone()));
        assert!(kungfu_warnings(&v).is_empty(), "{handle}: {v}");
        held.learn_call(&args, &v);
    }
    // the overview, with its own derived value, counts no wrong and no lost
    let o = body(c.call(
        "rdy_overview",
        json!({"kungfu": derived_value(pd.path(), "agent:tut", Some("r1"), "rdy_overview")}),
    ));
    if let Some(line) = o.get("kungfu").and_then(Value::as_str) {
        assert!(line.contains(" 0 lost, 0 wrong,"), "{line}");
    }
    assert!(kungfu_warnings(&o).is_empty(), "{o}");
}
