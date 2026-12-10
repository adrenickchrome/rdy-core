//! Clearing a suspect: the repin op (sus3).
use rdy_engine::*;
use rdy_model::BlockId;
use rdy_qa::fixtures::*;
use rdy_qa::invariants::check;
use serde_json::json;

fn claim_on_term(r: &mut Rdy) -> (String, String, String) {
    let res = write(r, "work", json!([
        {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Tx", "doc_type": "page"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}},
        {"op": "create", "type": "term", "id": "$t", "parent": "$s", "fields": {"name": "Ledger"}, "body": "Balances."},
        {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "Uses the {{$t}}."}
    ]))
    .unwrap();
    (
        res.created["$s"].clone(),
        res.created["$t"].clone(),
        res.created["$c"].clone(),
    )
}

#[test]
fn sus3_repin_clears_a_changed_suspect_as_a_recorded_change() {
    let (_d, mut r) = project();
    let (_s, t, c) = claim_on_term(&mut r);
    let scope = Scope::View("work".into());
    let (tid, cid) = (BlockId::parse(&t).unwrap(), BlockId::parse(&c).unwrap());
    write(
        &mut r,
        "work",
        json!([{"op": "update", "id": t, "body": "Balances in pence."}]),
    )
    .unwrap();
    assert_eq!(r.read().context(&scope, &cid).unwrap().suspects.len(), 1);
    let before = r.store().view("work").unwrap().changes.len();
    write(&mut r, "work", json!([{"op": "repin", "id": c}])).unwrap();
    assert!(r.read().context(&scope, &cid).unwrap().suspects.is_empty());
    assert_eq!(
        r.store().view("work").unwrap().changes.len(),
        before + 1,
        "recorded as a change"
    );
    assert_eq!(
        r.read().block(&scope, &cid).unwrap().pins[&tid],
        r.read().block(&scope, &tid).unwrap().content_hash()
    );
    check(&r, &scope).unwrap();
}

#[test]
fn sus3_repin_takes_only_targets_the_block_cites() {
    let (_d, mut r) = project();
    let (s, t, c) = claim_on_term(&mut r);
    let e = write(
        &mut r,
        "work",
        json!([{"op": "repin", "id": c, "targets": [s]}]),
    )
    .unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e}");
    let e = write(
        &mut r,
        "work",
        json!([
            {"op": "update", "id": t, "body": "Balances in pence."},
            {"op": "repin", "id": c, "targets": [t]}
        ]),
    )
    .unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e}");
    assert!(e.fix.contains("separate write"), "{e}");
}

/// Review Focus 3.
#[test]
fn sus3_repin_of_a_deleted_target_says_to_remove_the_reference() {
    let (_d, mut r) = project();
    let (_s, t, c) = claim_on_term(&mut r);
    write(&mut r, "work", json!([{"op": "delete", "id": t}])).unwrap();
    let e = write(&mut r, "work", json!([{"op": "repin", "id": c}])).unwrap_err();
    assert_eq!(e.code, "E_UNKNOWN_REF", "{e}");
    assert!(e.fix.contains("remove the reference"), "{e}");
}

#[test]
fn sus3_a_superseded_decision_stays_suspect_after_repin() {
    let (_d, mut r) = project();
    let (s, _t, _c) = claim_on_term(&mut r);
    let did = r
        .decide(
            &writer(),
            "work",
            DecisionInput {
                parent: s.clone(),
                statement: "Wallets move".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
        .clone();
    land(&mut r, "work").unwrap();
    let c2 = write(&mut r, "work", json!([{"op": "create", "type": "claim", "parent": s, "body": format!("Per {{{{{did}}}}}.")}]))
        .unwrap()
        .created["op0"]
        .clone();
    r.supersede(
        &writer(),
        "work",
        &did,
        None,
        DecisionInput {
            parent: s.clone(),
            statement: "Wallets stay".into(),
            ..Default::default()
        },
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    // the citation did not change, so a repin has nothing to do: it is refused, and the
    // suspect stays (a superseded or revoked target needs a changed citation)
    let e = write(&mut r, "work", json!([{"op": "repin", "id": c2}])).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e}");
    assert!(
        e.fix
            .contains("A superseded or revoked target needs a changed citation"),
        "{e}"
    );
    let sus: Vec<_> = r
        .read()
        .suspects(&Scope::Canon)
        .unwrap()
        .into_iter()
        .filter(|x| x.block.to_string() == c2)
        .collect();
    assert_eq!(sus.len(), 1, "{sus:?}");
    assert_eq!(sus[0].reason, "superseded");
}

#[test]
fn sus3_the_repin_op_is_documented() {
    assert!(
        rdy_mcp::tools::WRITE_OPS
            .iter()
            .any(|(n, s)| *n == "repin" && s.contains("\"targets\""))
    );
}

#[test]
fn sus3_noop_repin_warns_and_does_not_discard_sibling_write() {
    let (_d, mut r) = project();
    let (_s, t, c) = claim_on_term(&mut r);
    let scope = Scope::View("work".into());
    let cid = BlockId::parse(&c).unwrap();
    let before = r.store().view("work").unwrap().changes.len();
    let result = write(
        &mut r,
        "work",
        json!([
            {"op": "repin", "id": c},
            {"op": "update", "id": t, "body": "Balances in pence."}
        ]),
    )
    .unwrap();
    assert_eq!(r.store().view("work").unwrap().changes.len(), before + 1);
    assert_eq!(
        r.read()
            .block(&scope, &BlockId::parse(&t).unwrap())
            .unwrap()
            .body,
        "Balances in pence."
    );
    assert_eq!(
        r.read().context(&scope, &cid).unwrap().suspects.len(),
        1,
        "skipped repin must not clear the now-stale pin"
    );
    let warning = result
        .warnings
        .iter()
        .find(|w| w.code == "W_REPIN_NOOP")
        .expect("structured warning");
    assert_eq!(warning.severity, rdy_schema::Severity::Warning);
    assert_eq!(warning.block.as_ref(), Some(&cid));
    assert!(warning.message.contains("nothing to repin"));
}

#[test]
fn sus3_noop_rebalance_and_noop_repin_refuse_with_repin_issue() {
    let (_d, mut r) = project();
    let (s, _t, c) = claim_on_term(&mut r);
    let before = r.store().view("work").unwrap().changes.len();
    let e = write(
        &mut r,
        "work",
        json!([{"op": "rebalance", "parent": s}, {"op": "repin", "id": c}]),
    )
    .unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e}");
    assert!(e.message.contains("nothing to rebalance"), "{e}");
    assert_eq!(e.issues.len(), 1, "{e:?}");
    assert_eq!(e.issues[0].code, "W_REPIN_NOOP");
    assert_eq!(e.issues[0].block, Some(BlockId::parse(&c).unwrap()));
    assert_eq!(r.store().view("work").unwrap().changes.len(), before);
}

/// A repin that would change no pin is refused per op, like a no-op rebalance, not committed as
/// an empty change.
#[test]
fn sus3_a_repin_that_changes_no_pin_is_refused() {
    let (_d, mut r) = project();
    let (_s, t, c) = claim_on_term(&mut r);
    let before = r.store().view("work").unwrap().changes.len();
    // already pins the current version of what it cites
    let e = write(&mut r, "work", json!([{"op": "repin", "id": c}])).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e}");
    assert!(
        e.message.contains("already pins the current version"),
        "{e}"
    );
    assert!(e.message.contains(&c), "{e}");
    assert!(
        e.fix
            .contains("A superseded or revoked target needs a changed citation"),
        "{e}"
    );
    // cites nothing
    let e = write(&mut r, "work", json!([{"op": "repin", "id": t}])).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT", "{e}");
    assert_eq!(r.store().view("work").unwrap().changes.len(), before);
    // a changed pin still lands when a sibling repin has nothing to change
    write(
        &mut r,
        "work",
        json!([{"op": "update", "id": t, "body": "Balances in pence."}]),
    )
    .unwrap();
    let before = r.store().view("work").unwrap().changes.len();
    let result = write(
        &mut r,
        "work",
        json!([{"op": "repin", "id": c}, {"op": "repin", "id": t}]),
    )
    .unwrap();
    assert_eq!(
        result
            .warnings
            .iter()
            .filter(|w| w.code == "W_REPIN_NOOP")
            .count(),
        1
    );
    assert_eq!(
        result
            .warnings
            .iter()
            .find(|w| w.code == "W_REPIN_NOOP")
            .unwrap()
            .block,
        Some(BlockId::parse(&t).unwrap())
    );
    assert_eq!(r.store().view("work").unwrap().changes.len(), before + 1);
    assert!(
        r.read()
            .context(&Scope::View("work".into()), &BlockId::parse(&c).unwrap())
            .unwrap()
            .suspects
            .is_empty()
    );
}
