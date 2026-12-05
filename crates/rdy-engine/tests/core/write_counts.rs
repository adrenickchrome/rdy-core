//! What one write costs, counted (never timed): the store's durable syncs and the files it opens,
//! the graph carries, and the built-in pack parses of a read's config warnings.

use rdy_engine::*;
use rdy_model::*;
use rdy_store::durable_count::{DurableCounts, durable_counts};
use serde_json::json;

fn agent() -> Session {
    Session {
        actor: "agent:designer".into(),
        run: Some("run-1".into()),
        role: Role::Writer,
        kind: rdy_engine::SessionKind::Human,
    }
}

fn req(v: serde_json::Value) -> WriteRequest {
    WriteRequest {
        view: "work".into(),
        ops: serde_json::from_value(v).unwrap(),
        justification: None,
        message: "test".into(),
    }
}

/// A project with a page and a section on the view `work`, written twice so the view's build,
/// its graph and the store's segment are all warm; with the section's id.
fn warm() -> (tempfile::TempDir, Rdy, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let res = r
        .write(&agent(), req(json!([
            {"op": "create", "type": "doc", "id": "$doc", "fields": {"title": "Identity", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$doc", "fields": {"title": "Terms"}}
        ])))
        .unwrap();
    let section = res.created["$s"].clone();
    claim(&mut r, &section, "Balances live on the ledger.");
    (dir, r, section)
}

fn claim(r: &mut Rdy, parent: &str, body: &str) -> WriteResult {
    r.write(
        &agent(),
        req(json!([
            {"op": "create", "type": "claim", "id": "$c", "parent": parent, "body": body}
        ])),
    )
    .unwrap()
}

/// One write of one claim makes one file sync, the segment's: the index is applied without
/// durability and the write opens and creates no file.
const ONE_WRITE: DurableCounts = DurableCounts {
    file_syncs: 1,
    dir_syncs: 0,
    index_commits: 0,
    opened: 0,
    created: 0,
};

#[test]
fn r67037_one_write_syncs_n_times() {
    let (_d, mut r, section) = warm();
    for i in 0..3 {
        let before = durable_counts();
        claim(&mut r, &section, &format!("Claim {i} of the ledger."));
        let spent = durable_counts().since(&before);
        assert_eq!(spent, ONE_WRITE, "write {i}");
        assert_eq!(spent.syncs(), 1, "write {i}");
    }
}

/// The graph carries of one write of one claim: the write's receipt carries the view's graph
/// across its ops once, and the write's publish seeds the view's next build with that carry
/// (no second carry of the same graph); the in-flight build carries its own.
const ONE_WRITE_GRAPH_CARRIES: u64 = 2;

#[test]
fn r67037_one_write_carries_the_view_graph_once() {
    let (d, mut r, section) = warm();
    for i in 0..3 {
        let before = rdy_graph::carries_for_tests();
        claim(&mut r, &section, &format!("Claim {i} of the ledger."));
        assert_eq!(
            rdy_graph::carries_for_tests() - before,
            ONE_WRITE_GRAPH_CARRIES,
            "write {i}"
        );
    }
    // the seeded build is the one a carry makes: it equals the graph the project builds again
    // when it opens
    let scope = Scope::View("work".into());
    let carried = r.read().graph(&scope).unwrap();
    r.close().unwrap();
    let reopened = Rdy::open(d.path()).unwrap();
    assert_eq!(*carried, *reopened.read().graph(&scope).unwrap());
}

/// A read's config warnings parse the built-in pack at most once per process: after the first,
/// the pack is copied.
#[test]
fn r67037_config_warnings_parse_no_builtin_pack_after_the_first() {
    let (d, _r, _section) = warm();
    let _ = rdy_engine::config_levels::config_warnings_for_env(d.path());
    let before = rdy_schema::builtin_parses_for_tests();
    for _ in 0..3 {
        let _ = rdy_engine::config_levels::config_warnings_for_env(d.path());
    }
    assert_eq!(rdy_schema::builtin_parses_for_tests() - before, 0);
}
