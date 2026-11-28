//! r617 (D-TQ304): `publication_profile` and `authority_policy` apply a decision through
//! `implements`, written by a justification or named explicitly. Every other supporting type,
//! structural type and decision stays a closed recipient, and a reference, `decided_by` or
//! `affects` link from a configuration block does not apply a decision.
use rdy_engine::*;
use rdy_model::*;
use serde_json::{Value, json};

fn writer() -> Session {
    Session {
        actor: "agent:designer".into(),
        run: Some("run-1".into()),
        role: Role::Writer,
        kind: SessionKind::Human,
    }
}

fn work() -> Scope {
    Scope::View("work".into())
}

fn put(r: &mut Rdy, ops: Value, j: Option<Justification>) -> Result<WriteResult, RdyError> {
    r.write(
        &writer(),
        WriteRequest {
            view: "work".into(),
            ops: parse_ops(serde_json::from_value(ops).unwrap()).unwrap(),
            justification: j,
            message: String::new(),
        },
    )
}

fn implements(ids: &[&str]) -> Option<Justification> {
    Some(Justification::Implements(
        ids.iter().map(|i| BlockId::parse(i).unwrap()).collect(),
    ))
}

fn block(r: &Rdy, id: &str) -> Block {
    r.read()
        .block(&work(), &BlockId::parse(id).unwrap())
        .unwrap()
}

fn implements_of(r: &Rdy, id: &str) -> Vec<String> {
    block(r, id)
        .links
        .get("implements")
        .map(|l| l.iter().map(|l| l.target.to_string()).collect())
        .unwrap_or_default()
}

/// A project with an admin doc and a section holding it; returns (dir, project, admin, section).
fn setup() -> (tempfile::TempDir, Rdy, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let w = put(
        &mut r,
        json!([
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$admin", "fields": {"title": "Rows"}}
        ]),
        None,
    )
    .unwrap();
    (dir, r, w.created["$admin"].clone(), w.created["$s"].clone())
}

fn decision_op(key: &str, statement: &str, parent: &str) -> Value {
    json!({"op": "create", "type": "decision", "id": key, "parent": parent,
        "fields": {"statement": statement, "status": "proposed"}})
}

fn profile_op(key: &str, parent: &str) -> Value {
    json!({"op": "create", "type": "publication_profile", "id": key, "parent": parent,
        "fields": {"key": format!("site-{}", key.trim_start_matches('$')), "title": "Site", "audience": "org", "select": [parent]}})
}

fn policy_op(key: &str, parent: &str) -> Value {
    json!({"op": "create", "type": "authority_policy", "id": key, "parent": parent,
    "fields": {
        "key": "authority-policy",
        "agent_may_accept": [{
            "name": "decides", "actors": ["agent:*"], "lifecycle": "any",
            "justifications": ["implements", "editorial"], "decisions": "none",
            "basis": ["precedent"], "max_blocks": 20, "max_items": 20
        }],
        "roles": {"approvers": ["human:qa"]},
        "require": [{"when": "decision", "role": "approvers"}],
        "owners": []
    }})
}

fn unapplied(r: &mut Rdy) -> Vec<String> {
    let p = r
        .propose(&writer(), "work", "t", Some("test summary"))
        .unwrap();
    p.warnings
        .iter()
        .filter(|w| w.code == "W_UNAPPLIED_DECISION")
        .map(|w| w.block.as_ref().unwrap().to_string())
        .collect()
}

#[test]
fn r617_configuration_implements_applies_the_decision() {
    let (_d, mut r, admin, s) = setup();
    let w = put(
        &mut r,
        json!([
            decision_op("$d1", "The site is public", &s),
            decision_op("$d2", "Agents may decide two-way changes", &s),
            decision_op("$d3", "The org profile is named", &s),
            decision_op("$d4", "A second decision", &s)
        ]),
        None,
    )
    .unwrap();
    let (d1, d2, d3, d4) = (
        w.created["$d1"].clone(),
        w.created["$d2"].clone(),
        w.created["$d3"].clone(),
        w.created["$d4"].clone(),
    );
    // injected: a justification links each configuration block it writes
    let w = put(
        &mut r,
        json!([profile_op("$p", &admin), policy_op("$ap", &admin)]),
        implements(&[&d1, &d2]),
    )
    .unwrap();
    let (p, ap) = (w.created["$p"].clone(), w.created["$ap"].clone());
    assert_eq!(implements_of(&r, &p), vec![d1.clone(), d2.clone()]);
    assert_eq!(implements_of(&r, &ap), vec![d1.clone(), d2.clone()]);
    // explicit on a create: its own links stay first, the justified ones follow
    let mut op = profile_op("$q", &admin);
    op["links"] = json!({"implements": [d3.clone()]});
    let w = put(&mut r, json!([op]), implements(&[&d1, &d3])).unwrap();
    let q = w.created["$q"].clone();
    assert_eq!(implements_of(&r, &q), vec![d3.clone(), d1.clone()]);
    // explicit on an update: naming implements suppresses the write-level links
    put(
        &mut r,
        json!([{"op": "update", "id": q, "links": {"implements": [d3.clone()]}}]),
        implements(&[&d1, &d2]),
    )
    .unwrap();
    assert_eq!(implements_of(&r, &q), vec![d3.clone()]);
    // no duplicate: an existing link keeps its place, the missing ones follow in order
    let w = put(
        &mut r,
        json!([{"op": "update", "id": p, "fields": {"title": "Site again"}}]),
        implements(&[&d4, &d1, &d2]),
    )
    .unwrap();
    drop(w);
    assert_eq!(
        implements_of(&r, &p),
        vec![d1.clone(), d2.clone(), d4.clone()]
    );
    // the decisions are applied: no card lands unapplied
    assert_eq!(unapplied(&mut r), Vec::<String>::new());
}

#[test]
fn r617_supporting_and_structural_exclusions_stay_closed() {
    let (_d, mut r, admin, s) = setup();
    let w = put(&mut r, json!([decision_op("$d", "A ruling", &s)]), None).unwrap();
    let d = w.created["$d"].clone();
    let w = put(
        &mut r,
        json!([
            {"op": "create", "type": "finding", "id": "$f", "parent": s,
                "fields": {"statement": "A finding.", "evidence": [{"quote": "q"}]}},
            {"op": "create", "type": "source", "id": "$src", "parent": s,
                "fields": {"title": "Release", "kind": "release", "locator": "v2"}},
            decision_op("$d9", "Another ruling", &s),
            {"op": "create", "type": "folder", "id": "$fo", "fields": {"name": "dir", "title": "Dir"}},
            {"op": "create", "type": "doc", "id": "$doc", "fields": {"name": "other", "title": "Other", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$sec", "parent": "$doc", "fields": {"title": "More"}}
        ]),
        implements(&[&d]),
    );
    let w = match w {
        Ok(w) => w,
        Err(e) => panic!("{e} {:?}", e.issues),
    };
    for k in ["$f", "$src", "$d9", "$fo", "$doc", "$sec"] {
        assert_eq!(
            implements_of(&r, &w.created[k]),
            Vec::<String>::new(),
            "{k}"
        );
    }
    // a reference, decided_by or affects link from a configuration block applies nothing
    let w = put(
        &mut r,
        json!([
            decision_op("$e1", "Plain, with no content", &s),
            decision_op("$e2", "Decided by only", &s),
            decision_op("$e3", "Affects only", &s),
        ]),
        None,
    )
    .unwrap();
    let (e1, e2, e3) = (
        w.created["$e1"].clone(),
        w.created["$e2"].clone(),
        w.created["$e3"].clone(),
    );
    let p1 = profile_op("$p1", &admin);
    let mut p2 = policy_op("$p2", &admin);
    p2["links"] = json!({"decided_by": [e2.clone()]});
    let w = put(&mut r, json!([p1, p2]), None).unwrap();
    // an outgoing affects link to a configuration block applies nothing either
    put(
        &mut r,
        json!([{"op": "update", "id": e3, "links": {"affects": [w.created["$p1"].clone()]}}]),
        None,
    )
    .unwrap();
    let open = unapplied(&mut r);
    for e in [&e1, &e2] {
        assert!(open.contains(e), "{e} stays unapplied: {open:?}");
    }
    assert!(open.contains(&d), "{d} stays unapplied: {open:?}");
}
