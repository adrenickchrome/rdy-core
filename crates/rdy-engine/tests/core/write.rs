use rdy_engine::*;
use rdy_model::*;
use serde_json::json;

fn agent() -> Session {
    Session {
        actor: "agent:designer".into(),
        run: Some("run-1".into()),
        role: Role::Writer,
        kind: rdy_engine::SessionKind::Human,
    }
}

fn ops(v: serde_json::Value) -> Vec<OpInput> {
    serde_json::from_value(v).unwrap()
}

fn req(v: serde_json::Value) -> WriteRequest {
    WriteRequest {
        view: "work".into(),
        ops: ops(v),
        justification: None,
        message: "test".into(),
    }
}

fn project() -> (tempfile::TempDir, Rdy) {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    (dir, r)
}

fn skeleton(r: &mut Rdy) -> WriteResult {
    r.write(&agent(), req(json!([
        {"op": "create", "type": "doc", "id": "$doc", "fields": {"title": "Identity", "doc_type": "page"}},
        {"op": "create", "type": "section", "id": "$terms", "parent": "$doc", "fields": {"title": "Terms"}},
        {"op": "create", "type": "term", "id": "$ledger", "parent": "$terms", "fields": {"name": "Ledger"}, "body": "The record of balances."},
        {"op": "create", "type": "claim", "id": "$c1", "parent": "$terms", "body": "Balances live on the {{$ledger}}."}
    ]))).unwrap()
}

#[test]
fn placeholders_build_a_document_in_one_write() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let ledger = BlockId::parse(&res.created["$ledger"]).unwrap();
    let c1 = BlockId::parse(&res.created["$c1"]).unwrap();
    let claim = r.read().block(&Scope::View("work".into()), &c1).unwrap();
    assert_eq!(
        claim.body,
        format!("Balances live on the {{{{{ledger}}}}}.")
    );
    let term = r
        .read()
        .block(&Scope::View("work".into()), &ledger)
        .unwrap();
    assert_eq!(
        claim.pins[&ledger],
        term.content_hash(),
        "same-write targets are pinned to their stored content"
    );
    assert!(res.warnings.is_empty());
    assert!(
        r.read().materialized(&Scope::Canon).unwrap().is_empty(),
        "nothing in canon yet"
    );
}

#[test]
fn provenance_comes_from_the_session() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let change: Change = r.store().get(&res.change.parse().unwrap()).unwrap();
    assert_eq!(change.provenance.actor, "agent:designer");
    assert_eq!(change.provenance.run.as_deref(), Some("run-1"));
}

#[test]
fn references_to_existing_blocks_are_pinned() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let ledger_id = res.created["$ledger"].clone();
    let res2 = r.write(&agent(), req(json!([
        {"op": "create", "type": "claim", "parent": res.created["$terms"], "body": format!("See {{{{{ledger_id}}}}}.")}
    ]))).unwrap();
    let id = BlockId::parse(&res2.created["op0"]).unwrap();
    let scope = Scope::View("work".into());
    let ledger = r
        .read()
        .block(&scope, &BlockId::parse(&ledger_id).unwrap())
        .unwrap();
    let claim = r.read().block(&scope, &id).unwrap();
    assert_eq!(claim.pins[&ledger.id], ledger.content_hash());
}

#[test]
fn unknown_and_malformed_references_are_refused_and_nothing_is_written() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let before = r.store().view("work").unwrap().changes.len();
    let e = r.write(&agent(), req(json!([
        {"op": "create", "type": "claim", "parent": res.created["$terms"], "body": "See {{t-ZZZZZ}}."}
    ]))).unwrap_err();
    assert_eq!(e.code, "E_UNKNOWN_REF");
    assert!(e.message.contains("t-ZZZZZ"));
    let e = r.write(&agent(), req(json!([
        {"op": "create", "type": "claim", "parent": res.created["$terms"], "body": "See {{the ledger}}."}
    ]))).unwrap_err();
    assert_eq!(e.code, "E_UNKNOWN_REF");
    assert!(e.fix.contains("{{"), "{}", e.fix);
    assert_eq!(r.store().view("work").unwrap().changes.len(), before);
}

#[test]
fn validation_errors_carry_issues() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let e = r
        .write(
            &agent(),
            req(json!([
                {"op": "create", "type": "claim", "parent": res.created["$terms"], "body": ""}
            ])),
        )
        .unwrap_err();
    assert_eq!(e.code, "E_VALIDATION");
    assert_eq!(e.issues[0].code, "E_BODY_REQUIRED");
}

#[test]
fn stale_base_is_refused_with_the_current_hash() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let c1 = res.created["$c1"].clone();
    let scope = Scope::View("work".into());
    let v1 = r
        .read()
        .block(&scope, &BlockId::parse(&c1).unwrap())
        .unwrap()
        .version_hash();
    r.write(
        &agent(),
        req(json!([{"op": "update", "id": c1, "base": v1.to_string(), "body": "Edited once."}])),
    )
    .unwrap();
    let v2 = r
        .read()
        .block(&scope, &BlockId::parse(&c1).unwrap())
        .unwrap()
        .version_hash();
    let e = r.write(&agent(), req(json!([{"op": "update", "id": c1, "base": v1.to_string(), "body": "Edited twice."}]))).unwrap_err();
    assert_eq!(e.code, "E_STALE_BASE");
    assert!(e.fix.contains(&v2.to_string()));
}

#[test]
fn after_controls_sibling_order() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let terms = res.created["$terms"].clone();
    let ledger = res.created["$ledger"].clone();
    let res2 = r.write(&agent(), req(json!([
        {"op": "create", "type": "note", "parent": terms, "after": ledger, "body": "Between ledger and claim."}
    ]))).unwrap();
    let scope = Scope::View("work".into());
    let m = r.read().materialized(&scope).unwrap();
    let kids: Vec<String> = m
        .children(Some(&BlockId::parse(&terms).unwrap()))
        .iter()
        .map(|b| b.id.to_string())
        .collect();
    assert_eq!(
        kids,
        vec![
            ledger,
            res2.created["op0"].clone(),
            res.created["$c1"].clone()
        ]
    );
}

#[test]
fn permissions_and_structure_rules() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let reader = Session {
        role: Role::Reader,
        ..agent()
    };
    assert_eq!(
        r.write(
            &reader,
            req(json!([{"op": "delete", "id": res.created["$c1"]}]))
        )
        .unwrap_err()
        .code,
        "E_PERMISSION"
    );
    let e = r.write(&agent(), req(json!([
        {"op": "create", "type": "decision", "parent": res.created["$terms"], "fields": {"statement": "Use a ledger", "status": "accepted"}}
    ]))).unwrap_err();
    assert_eq!(e.code, "E_PERMISSION");
    assert_eq!(
        r.write(
            &agent(),
            req(json!([{"op": "delete", "id": res.created["$terms"]}]))
        )
        .unwrap_err()
        .code,
        "E_HAS_CHILDREN"
    );
    let canon_write = WriteRequest {
        view: "canon".into(),
        ops: ops(json!([{"op": "delete", "id": res.created["$c1"]}])),
        justification: None,
        message: String::new(),
    };
    assert_eq!(
        r.write(&agent(), canon_write).unwrap_err().code,
        "E_RESERVED_VIEW"
    );
    assert_eq!(
        r.write(
            &agent(),
            req(json!([{"op": "create", "type": "claim", "parent": "$nope", "body": "x"}]))
        )
        .unwrap_err()
        .code,
        "E_BAD_INPUT"
    );
}

#[test]
fn missing_skeleton_sections_are_warnings() {
    let (_d, mut r) = project();
    let res = r.write(&agent(), req(json!([
        {"op": "create", "type": "doc", "fields": {"title": "Overview", "doc_type": "overview"}}
    ]))).unwrap();
    let codes: Vec<_> = res.warnings.iter().map(|w| w.code).collect();
    assert_eq!(codes, vec!["W_SKELETON_MISSING", "W_SKELETON_MISSING"]); // Summary, Goals
}

fn approver() -> Session {
    Session {
        role: Role::Approver,
        ..agent()
    }
}

fn view_len(r: &Rdy) -> usize {
    r.store().view("work").unwrap().changes.len()
}

fn code(r: &mut Rdy, v: serde_json::Value) -> &'static str {
    r.write(&agent(), req(v)).unwrap_err().code
}

#[test]
fn move_into_own_subtree_is_refused() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let before = view_len(&r);
    let (doc, terms, ledger) = (
        res.created["$doc"].clone(),
        res.created["$terms"].clone(),
        res.created["$ledger"].clone(),
    );
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "move", "id": terms, "parent": terms}])
        ),
        "E_BAD_INPUT"
    );
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "move", "id": terms, "parent": ledger}])
        ),
        "E_BAD_INPUT"
    );
    assert_eq!(
        code(&mut r, json!([{"op": "move", "id": doc, "parent": terms}])),
        "E_BAD_INPUT"
    );
    assert_eq!(view_len(&r), before);
}

#[test]
fn successful_move_changes_parent_and_order() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let w = r.write(&agent(), req(json!([
        {"op": "create", "type": "section", "parent": res.created["$doc"], "fields": {"title": "More"}}
    ]))).unwrap();
    let more = w.created["op0"].clone();
    r.write(
        &agent(),
        req(json!([{"op": "move", "id": res.created["$c1"], "parent": more}])),
    )
    .unwrap();
    let scope = Scope::View("work".into());
    let c1 = r
        .read()
        .block(&scope, &BlockId::parse(&res.created["$c1"]).unwrap())
        .unwrap();
    assert_eq!(c1.parent.unwrap().to_string(), more);
    let m = r.read().materialized(&scope).unwrap();
    assert_eq!(m.children(Some(&BlockId::parse(&more).unwrap())).len(), 1);
}

#[test]
fn root_creates_keep_input_order_and_honour_after() {
    let (_d, mut r) = project();
    let res = r.write(&agent(), req(json!([
        {"op": "create", "type": "doc", "id": "$a", "fields": {"title": "A", "doc_type": "page"}},
        {"op": "create", "type": "doc", "id": "$b", "fields": {"title": "B", "doc_type": "page"}},
        {"op": "create", "type": "doc", "id": "$c", "after": "$a", "fields": {"title": "C", "doc_type": "page"}}
    ]))).unwrap();
    let m = r.read().materialized(&Scope::View("work".into())).unwrap();
    let roots: Vec<String> = m.children(None).iter().map(|b| b.id.to_string()).collect();
    assert_eq!(
        roots,
        vec![
            res.created["$a"].clone(),
            res.created["$c"].clone(),
            res.created["$b"].clone()
        ]
    );
}

#[test]
fn after_must_be_a_sibling_even_at_root() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let before = view_len(&r);
    let doc = res.created["$doc"].clone();
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "create", "type": "doc", "after": res.created["$terms"], "fields": {"title": "X", "doc_type": "page"}}])
        ),
        "E_BAD_INPUT"
    );
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "create", "type": "claim", "parent": doc, "after": res.created["$c1"], "body": "x"}])
        ),
        "E_BAD_INPUT"
    );
    assert_eq!(view_len(&r), before);
}

#[test]
fn placeholder_misuse_is_bad_input() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let terms = res.created["$terms"].clone();
    let e = r.write(&agent(), req(json!([{"op": "create", "type": "claim", "parent": terms, "body": "See {{$later}}."}]))).unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT");
    assert!(e.message.contains("$later"));
    assert_eq!(
        code(
            &mut r,
            json!([
                {"op": "create", "type": "claim", "id": "$x", "parent": terms, "body": "one"},
                {"op": "create", "type": "claim", "id": "$x", "parent": terms, "body": "two"}
            ])
        ),
        "E_BAD_INPUT"
    );
}

#[test]
fn a_block_cannot_be_touched_twice_including_delete_then_create() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let c1 = res.created["$c1"].clone();
    assert_eq!(
        code(
            &mut r,
            json!([
                {"op": "delete", "id": c1},
                {"op": "create", "type": "claim", "id": c1, "parent": res.created["$terms"], "body": "again"}
            ])
        ),
        "E_BAD_INPUT"
    );
    assert_eq!(
        code(
            &mut r,
            json!([
                {"op": "update", "id": c1, "body": "a"},
                {"op": "update", "id": c1, "body": "b"}
            ])
        ),
        "E_BAD_INPUT"
    );
}

#[test]
fn updates_keep_existing_pins_and_moves_keep_all_pins() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let scope = Scope::View("work".into());
    let (terms, ledger, c1) = (
        res.created["$terms"].clone(),
        res.created["$ledger"].clone(),
        res.created["$c1"].clone(),
    );
    let w = r.write(&agent(), req(json!([
        {"op": "create", "type": "claim", "parent": terms, "body": format!("About {{{{{ledger}}}}}.")}
    ]))).unwrap();
    let pinned = w.created["op0"].clone();
    let lid = BlockId::parse(&ledger).unwrap();
    let pid = BlockId::parse(&pinned).unwrap();
    let v1 = r.read().block(&scope, &lid).unwrap().content_hash();
    r.write(
        &agent(),
        req(json!([{"op": "update", "id": ledger, "body": "A newer definition."}])),
    )
    .unwrap();
    let v2 = r.read().block(&scope, &lid).unwrap().content_hash();
    assert_ne!(v1, v2);
    r.write(&agent(), req(json!([{"op": "update", "id": pinned, "body": format!("Edited about {{{{{ledger}}}}}.")}]))).unwrap();
    assert_eq!(
        r.read().block(&scope, &pid).unwrap().pins[&lid],
        v1,
        "existing pin kept on edit"
    );
    // c1 was pinned when the skeleton was written in one write: an edit keeps that pin
    let c1_pin = r
        .read()
        .block(&scope, &BlockId::parse(&c1).unwrap())
        .unwrap()
        .pins[&lid];
    r.write(
        &agent(),
        req(json!([{"op": "update", "id": c1, "body": format!("Now {{{{{ledger}}}}}.")}])),
    )
    .unwrap();
    assert_eq!(
        r.read()
            .block(&scope, &BlockId::parse(&c1).unwrap())
            .unwrap()
            .pins[&lid],
        c1_pin
    );
    // a reference new in this edit gets the current version
    let fresh = r.write(&agent(), req(json!([{"op": "create", "type": "claim", "parent": terms, "body": "No references yet."}]))).unwrap().created["op0"].clone();
    r.write(
        &agent(),
        req(json!([{"op": "update", "id": fresh, "body": format!("Now {{{{{ledger}}}}}.")}])),
    )
    .unwrap();
    assert_eq!(
        r.read()
            .block(&scope, &BlockId::parse(&fresh).unwrap())
            .unwrap()
            .pins[&lid],
        v2
    );
    // moves keep pins unchanged
    let sec = r.write(&agent(), req(json!([{"op": "create", "type": "section", "parent": res.created["$doc"], "fields": {"title": "Other"}}]))).unwrap();
    r.write(
        &agent(),
        req(json!([{"op": "move", "id": pinned, "parent": sec.created["op0"]}])),
    )
    .unwrap();
    assert_eq!(r.read().block(&scope, &pid).unwrap().pins[&lid], v1);
}

#[test]
fn remaining_rules_have_codes() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let (terms, c1, ledger) = (
        res.created["$terms"].clone(),
        res.created["$c1"].clone(),
        res.created["$ledger"].clone(),
    );
    assert_eq!(code(&mut r, json!([])), "E_BAD_INPUT");
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "update", "id": "b-ZZZZZ", "body": "x"}])
        ),
        "E_UNKNOWN_BLOCK"
    );
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "create", "type": "claim", "id": c1, "parent": terms, "body": "x"}])
        ),
        "E_ALREADY_EXISTS"
    );
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "update", "id": ledger, "fields": {"name": 1.5}}])
        ),
        "E_BAD_INPUT"
    );
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "update", "id": c1, "base": "nothex", "body": "x"}])
        ),
        "E_BAD_INPUT"
    );
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "create", "type": "claim", "parent": terms, "links": {"refines": [{"target": "t-ZZZZZ"}]}, "body": "x"}])
        ),
        "E_UNKNOWN_REF"
    );
}

#[test]
fn unset_removes_a_field_and_links_accept_placeholders() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let scope = Scope::View("work".into());
    let w0 = r.write(&agent(), req(json!([
        {"op": "create", "type": "requirement", "parent": res.created["$terms"], "fields": {"priority": "must"}, "body": "Must hold."}
    ]))).unwrap();
    let req_id = BlockId::parse(&w0.created["op0"]).unwrap();
    assert!(
        r.read()
            .block(&scope, &req_id)
            .unwrap()
            .fields
            .contains_key("priority")
    );
    r.write(
        &agent(),
        req(json!([{"op": "update", "id": req_id.to_string(), "unset": ["priority"]}])),
    )
    .unwrap();
    assert!(
        !r.read()
            .block(&scope, &req_id)
            .unwrap()
            .fields
            .contains_key("priority")
    );
    let w = r.write(&agent(), req(json!([
        {"op": "create", "type": "claim", "id": "$p", "parent": res.created["$terms"], "body": "Premise."},
        {"op": "create", "type": "claim", "id": "$q", "parent": res.created["$terms"], "body": "Conclusion.",
         "links": {"refines": [{"target": "$p"}]}}
    ]))).unwrap();
    let q = r
        .read()
        .block(&scope, &BlockId::parse(&w.created["$q"]).unwrap())
        .unwrap();
    let links: Vec<_> = q.links.values().flatten().collect();
    assert_eq!(links[0].target.to_string(), w.created["$p"]);
    let p = r.read().block(&scope, &links[0].target).unwrap();
    assert_eq!(q.pins[&p.id], p.content_hash());
}

#[test]
fn frozen_decisions_cannot_change() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let w = r.write(&approver(), req(json!([
        {"op": "create", "type": "decision", "parent": res.created["$terms"], "fields": {"statement": "Use a ledger", "status": "accepted"}}
    ]))).unwrap();
    let e = r
        .write(
            &agent(),
            req(json!([{"op": "update", "id": w.created["op0"], "body": "changed"}])),
        )
        .unwrap_err();
    assert_eq!(e.code, "E_FROZEN");
}

#[test]
fn a_failing_second_op_writes_nothing() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let before = view_len(&r);
    let blocks_before = r
        .read()
        .materialized(&Scope::View("work".into()))
        .unwrap()
        .len();
    let e = r.write(&agent(), req(json!([
        {"op": "create", "type": "claim", "id": "$ok", "parent": res.created["$terms"], "body": "Fine."},
        {"op": "update", "id": "b-ZZZZZ", "body": "x"}
    ]))).unwrap_err();
    assert_eq!(e.code, "E_UNKNOWN_BLOCK");
    assert_eq!(view_len(&r), before);
    assert_eq!(
        r.read()
            .materialized(&Scope::View("work".into()))
            .unwrap()
            .len(),
        blocks_before
    );
}

#[test]
fn same_write_references_are_pinned_in_dependency_order_and_later_edits_make_suspects() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let scope = Scope::View("work".into());
    let terms = res.created["$terms"].clone();
    // a chain built in one write: claim -> requirement -> term
    let w = r.write(&agent(), req(json!([
        {"op": "create", "type": "term", "id": "$t", "parent": terms, "fields": {"name": "Wallet"}, "body": "Holds a balance."},
        {"op": "create", "type": "requirement", "id": "$q", "parent": terms, "body": "Every member has one {{$t}}."},
        {"op": "create", "type": "claim", "id": "$c", "parent": terms, "body": "Per {{$q}}, wallets exist."}
    ]))).unwrap();
    let id = |k: &str| BlockId::parse(&w.created[k]).unwrap();
    let (t, q, c) = (
        r.read().block(&scope, &id("$t")).unwrap(),
        r.read().block(&scope, &id("$q")).unwrap(),
        r.read().block(&scope, &id("$c")).unwrap(),
    );
    assert_eq!(q.pins[&t.id], t.content_hash());
    assert_eq!(
        c.pins[&q.id],
        q.content_hash(),
        "pinned to the target's final content"
    );
    assert!(r.read().context(&scope, &c.id).unwrap().suspects.is_empty());

    r.write(
        &agent(),
        req(json!([{"op": "update", "id": t.id.to_string(), "body": "Holds a balance in pence."}])),
    )
    .unwrap();
    let sus = r.read().context(&scope, &q.id).unwrap().suspects;
    assert_eq!(sus.len(), 1);
    assert_eq!(
        (sus[0].target.clone(), sus[0].reason.as_str()),
        (Some(RowTarget::Block(t.id.clone())), "changed")
    );
}

#[test]
fn braces_in_code_and_diagrams_are_content_and_escapes_are_literal() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let scope = Scope::View("work".into());
    let (terms, ledger) = (
        res.created["$terms"].clone(),
        res.created["$ledger"].clone(),
    );
    let w = r.write(&agent(), req(json!([
        {"op": "create", "type": "term", "id": "$w", "parent": terms, "fields": {"name": "Wallet"}, "body": "Holds a balance."},
        {"op": "create", "type": "diagram", "id": "$dg", "parent": terms, "fields": {"lang": "mermaid", "alt": "flow"},
         "body": format!("graph TD\n  A{{{{Decide?}}}} --> B[{{{{{ledger}}}}}] --> C[{{{{$w}}}}]\n")},
        {"op": "create", "type": "code", "id": "$cd", "parent": terms, "fields": {"lang": "yaml"}, "body": "image: {{ .Values.image }}\nname: {{$w}}\n"},
        {"op": "create", "type": "claim", "id": "$c", "parent": terms, "body": r"Write \{{literal}} to show braces."}
    ]))).unwrap();
    let get = |r: &mut Rdy, k: &str| {
        r.read()
            .block(&scope, &BlockId::parse(&w.created[k]).unwrap())
            .unwrap()
    };
    let (wallet, dg, cd, c) = (
        get(&mut r, "$w"),
        get(&mut r, "$dg"),
        get(&mut r, "$cd"),
        get(&mut r, "$c"),
    );
    assert_eq!(
        dg.body,
        format!(
            "graph TD\n  A{{{{Decide?}}}} --> B[{{{{{ledger}}}}}] --> C[{{{{{}}}}}]\n",
            wallet.id
        ),
        "placeholders substitute in diagrams"
    );
    assert_eq!(dg.pins.len(), 2);
    assert_eq!(
        cd.body, "image: {{ .Values.image }}\nname: {{$w}}\n",
        "code bodies are left alone"
    );
    assert!(cd.pins.is_empty());
    assert_eq!(c.body, r"Write \{{literal}} to show braces.");
    assert!(c.pins.is_empty());
    // prose keeps strict checking
    assert_eq!(
        code(
            &mut r,
            json!([{"op": "create", "type": "claim", "parent": terms, "body": "{{not an id}}"}])
        ),
        "E_UNKNOWN_REF"
    );
}

#[test]
fn questions_cannot_be_deleted() {
    let (_d, mut r) = project();
    let res = skeleton(&mut r);
    let q = r.write(&agent(), req(json!([{"op": "create", "type": "question", "parent": res.created["$terms"], "fields": {"prompt": "Do wallets move?"}}]))).unwrap().created["op0"].clone();
    let e = r
        .write(&agent(), req(json!([{"op": "delete", "id": q}])))
        .unwrap_err();
    assert_eq!(e.code, "E_BAD_INPUT");
    assert!(e.message.contains("never deleted"), "{}", e.message);
}

#[test]
fn msw11_a_nonce_lookup_since_a_head_reads_only_the_changes_after_it() {
    let (_d, mut r) = project();
    let commit = |r: &mut Rdy, name: String, nonce: String| {
        let req = req(json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": name, "title": "D", "doc_type": "page"}}
        ]));
        let links = ChangeLinks {
            client_nonce: Some(nonce),
            ..Default::default()
        };
        r.write_linked(&agent(), req, links, None).unwrap();
    };
    for i in 0..30 {
        commit(&mut r, format!("old{i}"), format!("old-{i}"));
    }
    let since = r.read().view_head("work").unwrap().head.to_string();
    commit(&mut r, "mine".into(), "mine".into());
    // many other commits land in the view before the probe
    let others = 20;
    for i in 0..others {
        commit(&mut r, format!("other{i}"), format!("other-{i}"));
    }
    let st = r.read();
    let mine = st
        .change_by_nonce_since("work", "mine", &since, 10_000)
        .unwrap();
    assert!(mine.change.is_some() && !mine.capped, "{mine:?}");
    // the reads grow with the commits after the head, not with the history before it
    let after = others + 1;
    let absent = st
        .change_by_nonce_since("work", "none", &since, 10_000)
        .unwrap();
    assert_eq!((absent.change, absent.capped), (None, false));
    assert!(
        absent.read >= after && absent.read <= 2 * after,
        "{absent:?}"
    );
    let late = st.view_head("work").unwrap().head.to_string();
    let none_after = st
        .change_by_nonce_since("work", "none", &late, 10_000)
        .unwrap();
    assert_eq!(none_after.read, 0, "{none_after:?}");
}

/// Final review M3: the walk after a head stops at its limit, so a probe never stalls the
/// writer; a walk that stops before the head says so (`capped`), and a match within the limit is
/// still found.
#[test]
fn msw11_a_nonce_lookup_since_a_head_stops_at_its_limit() {
    let (_d, mut r) = project();
    let commit = |r: &mut Rdy, name: String, nonce: String| {
        let req = req(json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": name, "title": "D", "doc_type": "page"}}
        ]));
        let links = ChangeLinks {
            client_nonce: Some(nonce),
            ..Default::default()
        };
        r.write_linked(&agent(), req, links, None).unwrap();
    };
    commit(&mut r, "first".into(), "first".into());
    let since = r.read().view_head("work").unwrap().head.to_string();
    commit(&mut r, "mine".into(), "mine".into());
    for i in 0..10 {
        commit(&mut r, format!("other{i}"), format!("other-{i}"));
    }
    let st = r.read();
    let stopped = st.change_by_nonce_since("work", "mine", &since, 6).unwrap();
    assert_eq!(
        (stopped.change, stopped.capped),
        (None, true),
        "{stopped:?}"
    );
    assert!(stopped.read <= 6, "{stopped:?}");
    let newest = st
        .change_by_nonce_since("work", "other-9", &since, 6)
        .unwrap();
    assert!(newest.change.is_some() && !newest.capped, "{newest:?}");
    let all = st
        .change_by_nonce_since("work", "mine", &since, 10_000)
        .unwrap();
    assert!(all.change.is_some(), "{all:?}");
}

#[test]
fn hd3_the_op_tag_and_every_documented_field_still_parse() {
    let v = ops(json!([
        {"op": "create", "type": "claim", "id": "$c", "parent": "p", "after": "a", "fields": {"any": 1},
         "body": "b", "links": {"k": "t", "j": ["t"], "m": [{"target": "t", "part": "w"}, "u"]}},
        {"op": "create", "type": "claim", "before": "b"},
        {"op": "update", "id": "x", "base": "v", "fields": {}, "unset": ["f"], "body": "b",
         "links": {"k": [{"target": "t"}]}, "type": "note", "move_to": {"parent": "p", "after": "a"}},
        {"op": "update", "id": "x", "move_to": {"parent": "p", "before": "b"}},
        {"op": "move", "id": "x", "base": "v", "parent": "p", "before": "b"},
        {"op": "move", "id": "x", "after": "a"},
        {"op": "delete", "id": "x", "base": "v"},
        {"op": "rebalance"},
        {"op": "rebalance", "parent": "p"},
        {"op": "repin", "id": "x", "base": "v", "targets": ["t"]}
    ]));
    assert_eq!(v.len(), 10);
}

#[test]
fn hd3_parse_ops_names_the_op_and_the_nearest_field() {
    let e = parse_ops(vec![
        json!({"op": "rebalance"}),
        json!({"op": "delete", "id": "x", "bse": "v"}),
    ])
    .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT);
    assert_eq!(e.message, "op 1: unknown field \"bse\"");
    assert_eq!(e.fix, "did you mean \"base\"? the fields are id, base");
}

#[test]
fn hd3_a_link_key_typo_gets_a_link_fix() {
    let link = |key: &str| {
        let mut o = json!({"target": "t"});
        o[key] = json!("x");
        parse_ops(vec![
            json!({"op": "create", "type": "claim", "links": {"refines": [o]}}),
        ])
        .unwrap_err()
    };
    let e = link("prat");
    assert_eq!(e.code, E_BAD_INPUT);
    assert_eq!(e.message, "op 0: refines: unknown field \"prat\" in a link");
    assert_eq!(e.fix, "did you mean \"part\"? rename it");
    let e = link("zzz");
    assert_eq!(e.message, "op 0: refines: unknown field \"zzz\" in a link");
    assert_eq!(e.fix, "remove it; a link takes target and part");
}

#[test]
fn hd3_a_nested_unknown_field_names_its_path() {
    let e = parse_ops(vec![
        json!({"op": "update", "id": "x", "move_to": {"parent_id": "p"}}),
    ])
    .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT);
    assert_eq!(e.message, "op 0: unknown field \"move_to.parent_id\"");
    assert_eq!(
        e.fix,
        "did you mean \"parent\"? the fields are parent, after, before"
    );
    // a key of the op itself keeps its plain name, even when a nested object has one like it
    let e = parse_ops(vec![
        json!({"op": "update", "id": "x", "parent_id": "p", "fields": {"parent_id": 1}}),
    ])
    .unwrap_err();
    assert_eq!(e.message, "op 0: unknown field \"parent_id\"");
}

#[test]
fn hd3_nearest_is_the_closed_rule() {
    use rdy_engine::did_you_mean::nearest;
    assert_eq!(
        nearest("parent_id", &["id", "base", "parent", "after", "before"]),
        Some("parent")
    );
    assert_eq!(nearest("prent", &["id", "parent"]), Some("parent"));
    assert_eq!(nearest("arg", &["id", "op", "args"]), Some("args"));
    assert_eq!(nearest("zzz", &["id", "op", "args"]), None);
    assert_eq!(
        nearest("id_xyz", &["id"]),
        None,
        "a prefix under 3 characters never matches"
    );
}

/// `rdy_write`'s `markdown` op: the ops computed from the sent text, by anchor alone (D-1JVRB).
mod mdw3 {
    use super::{agent, project};
    use rdy_engine::markdown_write::{self as mw, DocOps};
    use rdy_engine::*;
    use rdy_model::*;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    pub(super) const DOC: &str = "d-00001";

    pub(super) fn bid(id: &str) -> BlockId {
        BlockId::parse(id).unwrap_or_else(|e| panic!("{id}: {e}"))
    }

    pub(super) fn scope() -> Scope {
        Scope::View("work".into())
    }

    pub(super) fn write(r: &mut Rdy, ops: Vec<OpInput>) -> WriteResult {
        r.write(
            &agent(),
            WriteRequest {
                view: "work".into(),
                ops,
                justification: None,
                message: "test".into(),
            },
        )
        .unwrap_or_else(|e| panic!("{e:?}"))
    }

    pub(super) fn create(kind: &str, id: &str, parent: &str, fields: Value, body: &str) -> Value {
        json!({"op": "create", "type": kind, "id": id, "parent": parent, "fields": fields, "body": body})
    }

    /// The doc `Guide` and the blocks of `ops`.
    pub(super) fn doc_of(ops: Vec<Value>) -> (tempfile::TempDir, Rdy) {
        let (d, mut r) = project();
        let doc = json!({"op": "create", "type": "doc", "id": DOC, "fields": {"title": "Guide", "doc_type": "page"}});
        let ops = std::iter::once(doc).chain(ops).collect();
        write(&mut r, parse_ops(ops).unwrap_or_else(|e| panic!("{e:?}")));
        (d, r)
    }

    pub(super) fn guide_ops() -> Vec<Value> {
        let title = |t: &str| json!({"title": t});
        vec![
            create("prose", "p-00001", DOC, json!({}), "Intro words."),
            create("section", "s-00001", DOC, title("Rules"), ""),
            create("claim", "c-00001", "s-00001", json!({}), "It holds."),
            create("claim", "c-00002", "s-00001", json!({}), "It also holds."),
            create("section", "s-00002", "s-00001", title("Details"), ""),
            create("prose", "p-00002", "s-00002", json!({}), "Deep words."),
            create("section", "s-00003", DOC, title("Data"), ""),
            create(
                "table",
                "tb-00001",
                "s-00003",
                json!({"columns": ["k", "n"], "rows": [["a\nb", 5], ["x", "y"]]}),
                "",
            ),
            create(
                "term",
                "t-00001",
                "s-00003",
                json!({"name": "Ledger", "aliases": ["book"]}),
                "The record.",
            ),
        ]
    }

    pub(super) fn guide() -> (tempfile::TempDir, Rdy) {
        doc_of(guide_ops())
    }

    pub(super) fn statuses(
        read: &ReadState,
        scope: &Scope,
        m: &Materialized,
    ) -> BTreeMap<BlockId, String> {
        let graph = read.graph(scope).unwrap();
        m.ids()
            .filter_map(|id| {
                let status = serde_json::to_value(graph.status(id)?).ok()?;
                Some((id.clone(), status["status"].as_str()?.to_string()))
            })
            .collect()
    }

    /// The whole doc as one page of the markdown read gives it.
    pub(super) fn text(r: &Rdy) -> String {
        let read = r.read();
        let m = read.materialized(&scope()).unwrap();
        let s = statuses(&read, &scope(), &m);
        mw::render_doc(read.pack(), &m, &bid(DOC), &s)
    }

    fn plan(r: &Rdy, sent: &str) -> Result<DocOps, RdyError> {
        let read = r.read();
        let m = read.materialized(&scope()).unwrap();
        let s = statuses(&read, &scope(), &m);
        mw::doc_ops(read.pack(), &m, &bid(DOC), &s, sent)
    }

    fn planned(r: &Rdy, sent: &str) -> DocOps {
        plan(r, sent).unwrap_or_else(|e| panic!("{e:?}\n{sent}"))
    }

    pub(super) fn block(r: &Rdy, id: &str) -> Block {
        r.read().block(&scope(), &bid(id)).unwrap()
    }

    /// The children of `parent`, in order.
    pub(super) fn children(r: &Rdy, parent: &str) -> Vec<String> {
        let read = r.read();
        let m = read.materialized(&scope()).unwrap();
        m.children(Some(&bid(parent)))
            .iter()
            .map(|b| b.id.to_string())
            .collect()
    }

    /// Each op as one line.
    fn shape(plan: &DocOps) -> Vec<String> {
        let at = |parent: &Option<String>, after: &Option<String>, before: &Option<String>| {
            let mut s = format!("in {}", parent.as_deref().unwrap_or("-"));
            if let Some(a) = after {
                s.push_str(&format!(" after {a}"));
            }
            if let Some(b) = before {
                s.push_str(&format!(" before {b}"));
            }
            s
        };
        plan.ops
            .iter()
            .map(|op| match op {
                OpInput::Create {
                    block_type,
                    id,
                    parent,
                    after,
                    before,
                    ..
                } => format!(
                    "create {block_type} {} {}",
                    id.as_deref().unwrap_or("?"),
                    at(parent, after, before)
                ),
                OpInput::Update {
                    id,
                    base,
                    fields,
                    unset,
                    body,
                    links,
                    block_type,
                    move_to,
                } => {
                    assert!(base.is_none() && links.is_none() && block_type.is_none());
                    let mut what: Vec<String> = fields.keys().cloned().collect();
                    what.extend(unset.iter().map(|u| format!("-{u}")));
                    what.extend(body.iter().map(|_| "body".to_string()));
                    let moved = move_to
                        .as_ref()
                        .map(|m| format!(" {}", at(&m.parent, &m.after, &m.before)))
                        .unwrap_or_default();
                    format!("update {id} [{}]{moved}", what.join(" "))
                }
                OpInput::Move {
                    id,
                    parent,
                    after,
                    before,
                    ..
                } => format!("move {id} {}", at(parent, after, before)),
                OpInput::Delete { id, .. } => format!("delete {id}"),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn ids(ids: &[BlockId]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    /// `text` with its one `from` as `to`.
    pub(super) fn edit(text: &str, from: &str, to: &str) -> String {
        assert_eq!(text.matches(from).count(), 1, "{from:?} in\n{text}");
        text.replacen(from, to, 1)
    }

    /// Applies the ops of `sent` and returns them as lines.
    fn apply(r: &mut Rdy, sent: &str) -> (Vec<String>, WriteResult) {
        let p = planned(r, sent);
        let lines = shape(&p);
        let res = write(r, p.ops);
        (lines, res)
    }

    /// The ids the write gave the new blocks of `p`, in text order.
    fn new_ids(p: &DocOps, res: &WriteResult) -> Vec<String> {
        p.creates
            .iter()
            .map(|c| res.created[&c.0].clone())
            .collect()
    }

    fn no_ops(r: &Rdy) {
        let sent = text(r);
        assert_eq!(shape(&planned(r, &sent)), Vec::<String>::new(), "{sent}");
    }

    #[test]
    fn mdw3_an_unedited_doc_gives_no_ops() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rdy-qa/fixtures/dump");
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "rdydump"))
            .collect();
        files.sort();
        let tmp = tempfile::tempdir().unwrap();
        let (mut loaded, mut docs, mut refused) = (0, 0, vec![]);
        for (i, file) in files.iter().enumerate() {
            let name = file.file_stem().unwrap().to_string_lossy().into_owned();
            let target = tmp.path().join(i.to_string());
            if let Err(e) = rdy_engine::load::load(file, &target) {
                // an increment of a chain does not load on its own
                let increment = name.ends_with("-chain-1") || name.ends_with("-chain-2");
                assert!(increment, "{name}: {e:?}");
                continue;
            }
            loaded += 1;
            // a holder's dump carries no project config
            let config = target.join(".rdy.yaml");
            if !config.exists() {
                std::fs::write(&config, "pack: rdy-standard\n").unwrap();
            }
            let r = match Rdy::open(&target) {
                Ok(r) => r,
                // a holder is not written
                Err(e) if e.message == "this store is a holder" => continue,
                Err(e) => panic!("{name}: {e:?}"),
            };
            let read = r.read();
            let views = read.view_names().into_iter().map(Scope::View);
            for scope in std::iter::once(Scope::Canon).chain(views) {
                let m = read.materialized(&scope).unwrap();
                let s = statuses(&read, &scope, &m);
                for doc in m.iter().filter(|b| b.block_type == "doc") {
                    docs += 1;
                    let sent = mw::render_doc(read.pack(), &m, &doc.id, &s);
                    match mw::doc_ops(read.pack(), &m, &doc.id, &s, &sent) {
                        Ok(p) => assert_eq!(shape(&p), Vec::<String>::new(), "{name}\n{sent}"),
                        Err(e) => refused.push(format!("{name} {}: {}", doc.id, e.message)),
                    }
                }
            }
        }
        // released fixtures are never removed, so these only grow
        assert!(loaded >= 38 && docs >= 1827, "{loaded} dumps, {docs} docs");
        assert_eq!(refused, Vec::<String>::new(), "{docs} docs");
        no_ops(&guide().1);
        no_ops(&supported().1);
    }

    #[test]
    fn mdw3_one_edited_paragraph_gives_one_update() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "Deep words.", "Deeper words.");
        let p = planned(&r, &sent);
        assert_eq!(ids(&p.updates), ["p-00002"]);
        assert!(p.creates.is_empty() && p.moves.is_empty() && p.deletes.is_empty());
        assert_eq!(apply(&mut r, &sent).0, ["update p-00002 [body]"]);
        assert_eq!(block(&r, "p-00002").body, "Deeper words.");

        let sent = edit(&text(&r), "# Guide", "# Handbook");
        assert_eq!(ids(&planned(&r, &sent).updates), [DOC]);
        assert_eq!(apply(&mut r, &sent).0, [format!("update {DOC} [title]")]);
        no_ops(&r);
    }

    #[test]
    fn mdw3_a_new_paragraph_gives_one_create() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "It holds.", "It holds.\n\nNew words.");
        let p = planned(&r, &sent);
        assert_eq!(p.creates.len(), 1);
        assert_eq!(p.creates[0].1, "prose");
        let (lines, res) = apply(&mut r, &sent);
        let name = &p.creates[0].0;
        assert_eq!(
            lines,
            [format!("create prose {name} in s-00001 after c-00001")]
        );
        let new = res.created[name].clone();
        assert_eq!(
            children(&r, "s-00001"),
            ["c-00001", &new, "c-00002", "s-00002"]
        );

        // first of its parent: ahead of the block that stays
        let sent = edit(&text(&r), "`p-00001`", "First words.\n\n`p-00001`");
        let lines = apply(&mut r, &sent).0;
        assert!(
            lines[0].ends_with(&format!("in {DOC} before p-00001")),
            "{lines:?}"
        );
        assert_eq!(children(&r, DOC)[1], "p-00001");

        // a new section with its blocks
        let sent = edit(
            &text(&r),
            "## Data",
            "## More\n\n```sh\nls\n```\n\n| a |\n| --- |\n| 1 |\n\n## Data",
        );
        let p = planned(&r, &sent);
        let kinds: Vec<&str> = p.creates.iter().map(|c| c.1).collect();
        assert_eq!(kinds, ["section", "code", "table"]);
        let (_, res) = apply(&mut r, &sent);
        let new = new_ids(&p, &res);
        assert_eq!(children(&r, &new[0]), new[1..]);
        assert_eq!(children(&r, DOC)[3], new[0]);
        no_ops(&r);
    }

    #[test]
    fn mdw3_a_missing_anchor_gives_one_delete() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let p = planned(&r, &sent);
        assert_eq!(ids(&p.deletes), ["c-00002"]);
        assert!(p.creates.is_empty() && p.moves.is_empty() && p.updates.is_empty());
        assert_eq!(apply(&mut r, &sent).0, ["delete c-00002"]);
        assert_eq!(children(&r, "s-00001"), ["c-00001", "s-00002"]);
        no_ops(&r);
    }

    #[test]
    fn mdw3_a_swap_moves_one_block() {
        let (_d, mut r) = guide();
        let sent = edit(
            &text(&r),
            "`c-00001` It holds.\n\n`c-00002` It also holds.",
            "`c-00002` It also holds.\n\n`c-00001` It holds.",
        );
        let p = planned(&r, &sent);
        // on a tie the later block in the text moves
        assert_eq!(ids(&p.moves), ["c-00001"]);
        assert!(p.updates.is_empty() && p.deletes.is_empty() && p.creates.is_empty());
        assert_eq!(
            apply(&mut r, &sent).0,
            ["move c-00001 in s-00001 after c-00002"]
        );
        assert_eq!(children(&r, "s-00001"), ["c-00002", "c-00001", "s-00002"]);
        no_ops(&r);
    }

    #[test]
    fn mdw3_the_fewest_blocks_move() {
        let claims = ["c-00001", "c-00002", "c-00003", "c-00004", "c-00005"];
        let ops = claims
            .iter()
            .map(|id| create("claim", id, DOC, json!({}), &format!("Text of {id}.")))
            .collect();
        let (_d, mut r) = doc_of(ops);
        let all = |order: &[&str]| {
            order
                .iter()
                .map(|id| format!("`{id}` Text of {id}."))
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let order = ["c-00005", "c-00001", "c-00002", "c-00003", "c-00004"];
        let sent = edit(&text(&r), &all(&claims), &all(&order));
        assert_eq!(ids(&planned(&r, &sent).moves), ["c-00005"]);
        apply(&mut r, &sent);
        assert_eq!(children(&r, DOC), order);

        // 2, 3 and 4 are the longest run in order: they stay
        let next = ["c-00002", "c-00003", "c-00005", "c-00004", "c-00001"];
        let sent = edit(&text(&r), &all(&order), &all(&next));
        assert_eq!(ids(&planned(&r, &sent).moves), ["c-00005", "c-00001"]);
        apply(&mut r, &sent);
        assert_eq!(children(&r, DOC), next);
        no_ops(&r);
    }

    #[test]
    fn mdw3_an_edited_and_moved_block_is_one_op() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00001` It holds.\n\n", "");
        let sent = edit(
            &sent,
            "Deep words.",
            "Deep words.\n\n`c-00001` It still holds.",
        );
        let p = planned(&r, &sent);
        assert_eq!(ids(&p.updates), ["c-00001"]);
        assert_eq!(ids(&p.moves), ["c-00001"]);
        assert!(p.deletes.is_empty() && p.creates.is_empty());
        assert_eq!(
            apply(&mut r, &sent).0,
            ["update c-00001 [body] in s-00002 after p-00002"]
        );
        assert_eq!(children(&r, "s-00002"), ["p-00002", "c-00001"]);
        no_ops(&r);
    }

    #[test]
    fn mdw3_a_changed_heading_level_moves_the_section() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "### Details", "## Details");
        let p = planned(&r, &sent);
        assert_eq!(ids(&p.moves), ["s-00002"]);
        assert!(p.updates.is_empty() && p.deletes.is_empty() && p.creates.is_empty());
        assert_eq!(
            apply(&mut r, &sent).0,
            [format!("move s-00002 in {DOC} after s-00001")]
        );
        assert_eq!(
            children(&r, DOC),
            ["p-00001", "s-00001", "s-00002", "s-00003"]
        );
        no_ops(&r);

        // and a section under the one before it
        let sent = edit(&text(&r), "## Data", "### Data");
        apply(&mut r, &sent);
        assert_eq!(
            children(&r, "s-00002"),
            ["p-00002", "s-00003"],
            "{}",
            text(&r)
        );
        no_ops(&r);
    }

    #[test]
    fn mdw3_two_sections_change_places_in_the_tree() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "### Details {#s-00002}\n\n", "");
        let sent = edit(
            &sent,
            "## Rules {#s-00001}",
            "## Details {#s-00002}\n\n### Rules {#s-00001}",
        );
        apply(&mut r, &sent);
        assert_eq!(children(&r, DOC), ["p-00001", "s-00002", "s-00003"]);
        assert_eq!(children(&r, "s-00002"), ["s-00001"]);
        assert_eq!(children(&r, "s-00001"), ["c-00001", "c-00002", "p-00002"]);
        no_ops(&r);
    }

    fn table(r: &Rdy) -> Value {
        let b = block(r, "tb-00001");
        json!([
            field_json(&b.fields["columns"]),
            field_json(&b.fields["rows"])
        ])
    }

    const TABLE: &str = "| k | n |\n| --- | --- |\n| a b | 5 |\n| x | y |";

    /// The table after the doc's table lines become `to`.
    fn table_after(to: &str) -> Value {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), TABLE, to);
        assert_eq!(ids(&planned(&r, &sent).updates), ["tb-00001"]);
        apply(&mut r, &sent);
        no_ops(&r);
        table(&r)
    }

    #[test]
    fn mdw3_an_unchanged_cell_keeps_its_stored_value() {
        // another cell of the same row
        assert_eq!(
            table_after("| k | n |\n| --- | --- |\n| a b | 6 |\n| x | y |"),
            json!([["k", "n"], [["a\nb", "6"], ["x", "y"]]])
        );
        assert_eq!(
            table_after("| k | n |\n| --- | --- |\n| c | 5 |\n| x | y |"),
            json!([["k", "n"], [["c", 5], ["x", "y"]]])
        );
        // a row added above an edited one
        assert_eq!(
            table_after("| k | n |\n| --- | --- |\n| new | 1 |\n| c | 5 |\n| x | y |"),
            json!([["k", "n"], [["new", "1"], ["c", 5], ["x", "y"]]])
        );
        // the rows in another order, one edited, one added
        assert_eq!(
            table_after("| k | n |\n| --- | --- |\n| x | y |\n| a b | 7 |\n| new | 1 |"),
            json!([["k", "n"], [["x", "y"], ["a\nb", "7"], ["new", "1"]]])
        );
        // a first column added with a cell edit
        assert_eq!(
            table_after("| i | k | n |\n| --- | --- | --- |\n| 1 | a b | 5 |\n| 2 | x | z |"),
            json!([["i", "k", "n"], [["1", "a\nb", 5], ["2", "x", "z"]]])
        );
        // a first column and a first row added, a column renamed and a cell edited
        assert_eq!(
            table_after(
                "| i | k | m |\n| --- | --- | --- |\n| 0 | q | 0 |\n| 1 | a b | 5 |\n| 2 | w | y |"
            ),
            json!([
                ["i", "k", "m"],
                [["0", "q", "0"], ["1", "a\nb", 5], ["2", "w", "y"]]
            ])
        );
        // a column removed
        assert_eq!(
            table_after("| n |\n| --- |\n| 5 |\n| y |"),
            json!([["n"], [[5], ["y"]]])
        );
    }

    #[test]
    fn mdw3_a_table_rewritten_past_the_alignment_bound_still_gives_one_update() {
        let rows: Vec<Value> = (0..1500).map(|i| json!([format!("k{i}"), i])).collect();
        let (_d, mut r) = doc_of(vec![create(
            "table",
            "tb-00001",
            DOC,
            json!({"columns": ["k", "n"], "rows": rows}),
            "",
        )]);
        // every row changes its first cell: each keeps its number
        let sent = text(&r).replace("| k", "| q");
        let sent = edit(&sent, "| q | n |", "| k | n |");
        // and one hostile row with very many cells
        let wide = format!("\n|{}", " z |".repeat(100_000));
        let sent = edit(
            &sent,
            "| q1499 | 1499 |",
            &format!("| q1499 | 1499 |{wide}"),
        );
        assert_eq!(apply(&mut r, &sent).0, ["update tb-00001 [rows]"]);
        let b = block(&r, "tb-00001");
        let rows = field_json(&b.fields["rows"]);
        assert_eq!(rows.as_array().unwrap().len(), 1501);
        assert_eq!(rows[0], json!(["q0", 0]));
        assert_eq!(rows[1499], json!(["q1499", 1499]));
    }

    #[test]
    fn mdw3_a_stored_crlf_reads_as_unchanged() {
        let ops = vec![
            create(
                "prose",
                "p-00001",
                DOC,
                json!({}),
                "One.\r\nTwo.\r\n\r\nThree.",
            ),
            create(
                "term",
                "t-00001",
                DOC,
                json!({"name": "Led\r\nger"}),
                "A\r\nB.",
            ),
            create(
                "flow",
                "f-00001",
                DOC,
                json!({"name": "Sh\r\nip", "steps": ["Build\r\nit", "Ship"]}),
                "Then\r\nrest.",
            ),
            create("code", "cd-00001", DOC, json!({"lang": "sh"}), "ls\r\npwd"),
            create(
                "diagram",
                "dg-00001",
                DOC,
                json!({"lang": "mermaid", "alt": "A\r\nB"}),
                "graph TD\r\nA-->B",
            ),
            create(
                "table",
                "tb-00001",
                DOC,
                json!({"columns": ["a\r\nb"], "rows": [["c\r\nd"]]}),
                "",
            ),
        ];
        let (_d, mut r) = doc_of(ops);
        let stored = block(&r, "p-00001").body;
        assert!(stored.contains("\r\n"), "{stored:?}");
        no_ops(&r);
        // a client may send either line break
        let sent = text(&r).replace("\r\n", "\n").replace('\n', "\r\n");
        assert_eq!(shape(&planned(&r, &sent)), Vec::<String>::new(), "{sent}");
        // an edit beside them leaves them as stored
        let sent = edit(&text(&r), "2. Ship", "2. Send");
        assert_eq!(apply(&mut r, &sent).0, ["update f-00001 [steps]"]);
        assert_eq!(
            field_json(&block(&r, "f-00001").fields["steps"]),
            json!(["Build\r\nit", "Send"])
        );
        assert_eq!(block(&r, "p-00001").body, stored);
    }

    #[test]
    fn mdw3_a_deleted_section_moves_its_kept_blocks() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "## Rules {#s-00001}\n\n", "");
        let sent = edit(&sent, "`c-00002` It also holds.\n\n", "");
        let p = planned(&r, &sent);
        assert_eq!(ids(&p.moves), ["c-00001", "s-00002"]);
        assert_eq!(ids(&p.deletes), ["s-00001", "c-00002"]);
        assert_eq!(
            apply(&mut r, &sent).0,
            [
                format!("move c-00001 in {DOC} after p-00001"),
                format!("move s-00002 in {DOC} after c-00001"),
                "delete c-00002".into(),
                "delete s-00001".into(),
            ]
        );
        assert_eq!(
            children(&r, DOC),
            ["p-00001", "c-00001", "s-00002", "s-00003"]
        );
        no_ops(&r);
    }

    /// The guide with a decision and its rationale among `Rules`' claims, and a question in
    /// `Data`.
    pub(super) fn supported() -> (tempfile::TempDir, Rdy) {
        let mut ops = guide_ops();
        ops.insert(
            3,
            create(
                "decision",
                "D-00001",
                "s-00001",
                json!({"statement": "We ship.", "status": "proposed"}),
                "Why.",
            ),
        );
        ops.insert(
            4,
            create("rationale", "ra-00001", "D-00001", json!({}), "Because."),
        );
        ops.push(create(
            "question",
            "Q-00001",
            "s-00003",
            json!({"prompt": "When?"}),
            "",
        ));
        doc_of(ops)
    }

    /// The text of the block whose entry starts with `start`, with the blank line after it.
    pub(super) fn entry_of(text: &str, start: &str) -> String {
        let from = text
            .find(start)
            .unwrap_or_else(|| panic!("{start} in\n{text}"));
        let to = from + text[from..].find("\n\n").unwrap() + 2;
        text[from..to].to_string()
    }

    #[test]
    fn mdw3_supporting_blocks_never_change() {
        let (_d, mut r) = supported();
        let read = text(&r);
        let decision = entry_of(&read, "> `D-00001`");
        let rationale = entry_of(&read, "`ra-00001`");
        let question = entry_of(&read, "`Q-00001`");
        let none = |sent: &str| {
            assert_eq!(shape(&planned(&r, sent)), Vec::<String>::new(), "{sent}");
        };
        // a missing one stays
        for gone in [&decision, &rationale, &question] {
            none(&edit(&read, gone, ""));
        }
        // one that moves in the text is not moved, and nothing moves around it
        for moved in [&decision, &rationale, &question] {
            let cut = edit(&read, moved, "");
            none(&edit(&cut, "`p-00001`", &format!("{moved}`p-00001`")));
            none(&edit(&cut, "`t-00001`", &format!("{moved}`t-00001`")));
        }
        // one whose text changed refuses and names it
        for (from, to, id) in [
            ("We ship.", "We wait.", "D-00001"),
            ("Because.", "So.", "ra-00001"),
            ("When?", "Where?", "Q-00001"),
        ] {
            let e = plan(&r, &edit(&read, from, to)).unwrap_err();
            assert_eq!(e.code, "E_BAD_INPUT");
            assert!(e.message.starts_with(id), "{e:?}");
            assert_eq!(
                e.fix,
                "keep its text as read; change it with an update op; if the block changed after your read, read the doc again"
            );
        }
        // a new block goes on the side of a supporting block where the text has it
        let sent = edit(&read, &decision, &format!("Before it.\n\n{decision}"));
        let sent = edit(&sent, &rationale, &format!("{rationale}After it.\n\n"));
        let p = planned(&r, &sent);
        let (_, res) = apply(&mut r, &sent);
        let new = new_ids(&p, &res);
        assert_eq!(
            children(&r, "s-00001"),
            ["c-00001", &new[0], "D-00001", &new[1], "c-00002", "s-00002"]
        );
        no_ops(&r);

        // a decision moved ahead of a claim stays put, so a new block between the two in the
        // text lands before the claim
        let (_d, mut r) = supported();
        let cut = edit(&text(&r), &decision, "");
        let sent = edit(
            &cut,
            "`c-00001`",
            &format!("{decision}Between.\n\n`c-00001`"),
        );
        let p = planned(&r, &sent);
        let (_, res) = apply(&mut r, &sent);
        let new = new_ids(&p, &res);
        assert_eq!(
            children(&r, "s-00001"),
            [&new[0], "c-00001", "D-00001", "c-00002", "s-00002"]
        );
    }

    #[test]
    fn mdw3_a_section_that_holds_a_decision_is_not_deleted() {
        let (_d, r) = supported();
        let read = text(&r);
        let from = read.find("## Rules").unwrap();
        let to = read.find("## Data").unwrap();
        let without = format!("{}{}", &read[..from], &read[to..]);
        // with the decision's text kept, or not, and with only the heading gone
        let decision = entry_of(&read, "> `D-00001`");
        let kept = edit(&without, "`p-00001`", &format!("{decision}`p-00001`"));
        let heading = edit(&read, "## Rules {#s-00001}\n\n", "");
        for sent in [without, kept, heading] {
            let e = plan(&r, &sent).unwrap_err();
            assert_eq!(e.code, "E_BAD_INPUT", "{e:?}");
            assert!(
                e.message.contains("s-00001") && e.message.contains("D-00001"),
                "{e:?}"
            );
        }
        let from = read.find("## Data").unwrap();
        let to = read.rfind("`/d-00001@").unwrap();
        let e = plan(&r, &format!("{}{}", &read[..from], &read[to..])).unwrap_err();
        assert!(
            e.message.contains("s-00003") && e.message.contains("Q-00001"),
            "{e:?}"
        );
    }

    #[test]
    fn mdw3_hidden_fields_and_links_stay() {
        let mut ops = guide_ops();
        ops.push(
            json!({"op": "create", "type": "requirement", "id": "r-00001", "parent": "s-00003",
            "fields": {"priority": "must"}, "body": "It must.",
            "links": {"describes": ["c-00001"]}}),
        );
        let (_d, mut r) = doc_of(ops);
        let before = block(&r, "r-00001");
        let sent = edit(&text(&r), "It must.", "It must, see {{c-00002}}.");
        let sent = edit(&sent, "The record.", "The whole record.");
        let sent = edit(&sent, "## Data", "## Facts");
        assert_eq!(
            apply(&mut r, &sent).0,
            [
                "update s-00003 [title]",
                "update t-00001 [body]",
                "update r-00001 [body]"
            ]
        );
        let after = block(&r, "r-00001");
        assert_eq!(after.fields, before.fields);
        assert_eq!(after.links, before.links);
        // the reference stays a reference
        assert_eq!(after.body, "It must, see {{c-00002}}.");
        assert!(after.pins.contains_key(&bid("c-00002")));
        assert_eq!(
            field_json(&block(&r, "t-00001").fields["aliases"]),
            json!(["book"])
        );
        no_ops(&r);
    }

    #[test]
    fn mdw3_a_doc_that_does_not_read_back_is_refused() {
        let refused = |r: &Rdy, id: &str| {
            let read = text(r);
            let edited = edit(&read, "# Guide", "# Other");
            for sent in [&read, &edited] {
                let e = plan(r, sent).unwrap_err();
                assert_eq!(e.code, "E_BAD_INPUT", "{e:?}");
                assert!(
                    e.message.starts_with(&format!(
                        "block {id} of doc {DOC} does not read back unchanged"
                    )),
                    "{e:?}"
                );
                assert_eq!(
                    e.fix,
                    "change this doc with create, update, move and delete ops"
                );
            }
        };
        // a body that holds its own end mark line
        let ops = vec![
            create("prose", "p-00001", DOC, json!({}), "Fine."),
            create(
                "prose",
                "p-00002",
                DOC,
                json!({}),
                "One.\n\n`/p-00002`\n\nTwo.",
            ),
        ];
        refused(&doc_of(ops).1, "p-00002");
        // sections nested past heading level 6
        let mut parent = DOC;
        let mut ops = vec![];
        for id in [
            "s-00001", "s-00002", "s-00003", "s-00004", "s-00005", "s-00006",
        ] {
            ops.push(create("section", id, parent, json!({"title": id}), ""));
            parent = id;
        }
        ops.push(create("prose", "p-00001", parent, json!({}), "Deep."));
        refused(&doc_of(ops).1, "s-00006");
        // a section title of two lines, which no heading can carry
        let ops = vec![
            create("prose", "p-00001", DOC, json!({}), "Fine."),
            create(
                "section",
                "s-00001",
                DOC,
                json!({"title": "Two\nlines"}),
                "",
            ),
        ];
        refused(&doc_of(ops).1, "s-00001");

        // the pure step refuses such a doc whatever tree it is given
        let (_d, mut r) = doc_of(vec![create("prose", "p-00001", DOC, json!({}), "Text.")]);
        let sent = text(&r);
        let tree = {
            let read = r.read();
            let m = read.materialized(&scope()).unwrap();
            mw::read_doc(read.pack(), &m, &bid(DOC), &BTreeMap::new(), &sent).unwrap()
        };
        let update = json!({"op": "update", "id": "p-00001", "body": "One.\n\n`/p-00001`\n\nTwo."});
        write(&mut r, parse_ops(vec![update]).unwrap());
        let read = r.read();
        let m = read.materialized(&scope()).unwrap();
        let e = mw::compute_ops(read.pack(), &m, &bid(DOC), &BTreeMap::new(), &tree).unwrap_err();
        assert!(e.message.starts_with("block p-00001"), "{e:?}");
    }

    #[test]
    fn mdw3_the_same_text_twice_is_not_matched() {
        let (_d, mut r) = guide();
        // a copy without an anchor is new, even ahead of the block it copies
        let sent = edit(&text(&r), "`c-00001`", "It holds.\n\n`c-00001`");
        let p = planned(&r, &sent);
        assert_eq!(p.creates.len(), 1);
        assert!(p.updates.is_empty() && p.moves.is_empty() && p.deletes.is_empty());
        // without its anchor a block is deleted, and its text is a new block
        let sent = edit(&text(&r), "`c-00001` It holds.", "It holds.");
        let p = planned(&r, &sent);
        assert_eq!(ids(&p.deletes), ["c-00001"]);
        assert_eq!(p.creates.len(), 1);
        assert!(p.updates.is_empty() && p.moves.is_empty());
        let (lines, res) = apply(&mut r, &sent);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_ne!(new_ids(&p, &res), ["c-00001"]);
        no_ops(&r);
    }

    /// A small fixed generator, so a failing edit can be run again.
    struct Rand(u64);

    impl Rand {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) % n as u64) as usize
        }
    }

    /// A read's blocks, apart from the ids in `new`, the end marks and the heading levels.
    fn plain_blocks(text: &str, new: &[String]) -> Vec<String> {
        let mut text = text.to_string();
        for id in new {
            for anchor in [
                format!("`{id}` "),
                format!("`{id}`\n\n"),
                format!(" {{#{id}}}"),
            ] {
                text = text.replace(&anchor, "");
            }
        }
        text.split("\n\n")
            .filter(|c| !c.starts_with("`/"))
            .map(|c| c.trim_start_matches('#').to_string())
            .collect()
    }

    #[test]
    fn mdw3_the_applied_ops_read_as_the_sent_text() {
        for seed in 0..80 {
            let mut ops = guide_ops();
            ops.push(create("claim", "c-00003", "s-00001", json!({}), "Last."));
            let (_d, mut r) = doc_of(ops);
            // a claim after the subsection, so that the read has a section end mark
            let read = text(&r);
            assert!(read.contains("`/s-00002`"), "{read}");
            let mut chunks: Vec<String> = read.split("\n\n").map(String::from).collect();
            let mut rand = Rand(seed);
            // a table is one chunk, so that no edit parts its anchor from its rows
            let table = chunks.iter().position(|c| c.starts_with("`tb-")).unwrap();
            let rows = chunks.remove(table + 1);
            chunks[table] = format!("{}\n\n{rows}", chunks[table]);
            for step in 0..8 {
                // the chunks that are one content block: not the title, a heading or a mark
                let at: Vec<usize> = (1..chunks.len() - 1)
                    .filter(|&i| !chunks[i].starts_with('#') && !chunks[i].starts_with("`/"))
                    .collect();
                let kind = if at.is_empty() { 4 } else { rand.below(5) };
                match kind {
                    0 => {
                        let i = at[rand.below(at.len())];
                        if !chunks[i].starts_with("`tb-") {
                            chunks[i].push_str(&format!(" Edit {step}."));
                        }
                    }
                    1 => {
                        chunks.remove(at[rand.below(at.len())]);
                    }
                    2 => {
                        let c = chunks.remove(at[rand.below(at.len())]);
                        let to = 1 + rand.below(chunks.len() - 1);
                        chunks.insert(to, c);
                    }
                    3 => {
                        let to = 1 + rand.below(chunks.len() - 1);
                        chunks.insert(to, format!("###### Added {step}"));
                    }
                    _ => {
                        let to = 1 + rand.below(chunks.len() - 1);
                        chunks.insert(to, format!("Added {step}."));
                    }
                }
            }
            let sent = chunks.join("\n\n");
            let tree = {
                let read = r.read();
                let m = read.materialized(&scope()).unwrap();
                mw::read_doc(read.pack(), &m, &bid(DOC), &BTreeMap::new(), &sent)
                    .unwrap_or_else(|e| panic!("seed {seed}: {e:?}\n{sent}"))
            };
            let p = planned(&r, &sent);
            let mut seen = BTreeSet::new();
            for line in shape(&p) {
                let id = line.split(' ').nth(1).unwrap().to_string();
                if !line.starts_with("create") {
                    assert!(seen.insert(id), "seed {seed}: two ops for a block: {line}");
                }
            }
            let res = write(&mut r, p.ops.clone());
            let new = new_ids(&p, &res);
            let got = text(&r);
            assert_eq!(
                plain_blocks(&got, &new),
                plain_blocks(&sent, &new),
                "seed {seed}: {:?}\n{sent}\n----\n{got}",
                shape(&p)
            );
            // every block is where the text has it
            let name = |i: usize| match &tree.nodes[i].block {
                mw::NodeBlock::Anchored { id, .. } => id.to_string(),
                mw::NodeBlock::New { .. } => res.created[&format!("$md{i}")].clone(),
            };
            let mut want: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (i, n) in tree.nodes.iter().enumerate() {
                let parent = n.parent.map_or(DOC.to_string(), name);
                want.entry(parent).or_default().push(name(i));
            }
            for (parent, kids) in want {
                assert_eq!(children(&r, &parent), kids, "seed {seed}: {parent}\n{sent}");
            }
            no_ops(&r);
        }
    }
}

/// `rdy_write`'s `markdown` op in the write path (D-1JVRB).
mod mdw4 {
    use super::agent;
    use super::mdw3::*;
    use crate::common;
    use rdy_engine::brief::expand_error;
    use rdy_engine::markdown_write as mw;
    use rdy_engine::tensions::TensionKind;
    use rdy_engine::*;
    use rdy_model::*;
    use serde_json::{Value, json};

    const KEPT_FIX: &str = "to keep the block, put its anchor back at the start of its block, and look before it for an unclosed code fence or comment or a lost blank line; to delete it, take its anchor out too";

    fn founder() -> Session {
        Session::human("human:founder".into(), Role::Approver).unwrap()
    }

    fn land(r: &mut Rdy, view: &str) {
        let p = r
            .propose(&agent(), view, view, Some(common::TEST_SUMMARY))
            .unwrap();
        common::confirm_exceptions(r, &founder(), &p);
        r.land(&founder(), &p.id).unwrap();
    }

    fn md(id: &str, sent: &str) -> Value {
        json!({"op": "markdown", "id": id, "markdown": sent})
    }

    fn put(r: &mut Rdy, ops: Vec<Value>) -> WriteResult {
        write(r, parse_ops(ops).unwrap_or_else(|e| panic!("{e:?}")))
    }

    /// A write of `ops` to `view` that cites `brief`.
    fn send_in(
        r: &mut Rdy,
        view: &str,
        ops: Vec<Value>,
        justification: Option<Justification>,
        brief: Option<&str>,
    ) -> Result<WriteResult, RdyError> {
        let req = WriteRequest {
            view: view.into(),
            ops: parse_ops(ops)?,
            justification,
            message: "markdown".into(),
        };
        r.write_briefed(&agent(), req, brief.map(String::from))
    }

    fn send_with(r: &mut Rdy, sent: &str, brief: Option<&str>) -> Result<WriteResult, RdyError> {
        send_in(r, "work", vec![md(DOC, sent)], None, brief)
    }

    /// A registered briefing of `ids` as they are in `work`.
    fn briefing(r: &Rdy, ids: &[&str]) -> String {
        let cov = Coverage {
            ids: ids.iter().map(|i| i.to_string()).collect(),
            path: None,
        };
        let b = r.read().brief(&scope(), &cov, None).expect("brief");
        b.register(&r.briefs());
        b.base.token
    }

    /// The Markdown write of `sent`, citing a briefing of the doc.
    fn send(r: &mut Rdy, sent: &str) -> Result<WriteResult, RdyError> {
        let token = briefing(r, &[DOC]);
        send_with(r, sent, Some(&token))
    }

    fn sent_ok(r: &mut Rdy, sent: &str) -> WriteResult {
        send(r, sent).unwrap_or_else(|e| panic!("{e:?}\n{sent}"))
    }

    /// The token a refusal gives, as the tools expand it.
    fn refusal_token(r: &Rdy, e: RdyError) -> (RdyError, String) {
        let e = expand_error(e, &r.read(), "work", &r.briefs(), None);
        let token = e
            .briefing
            .as_ref()
            .and_then(|b| b["base"]["token"].as_str());
        let token = token
            .unwrap_or_else(|| panic!("no token: {e:?}"))
            .to_string();
        (e, token)
    }

    /// The refusal of `sent`, which writes nothing.
    fn refused(r: &mut Rdy, sent: &str) -> RdyError {
        refused_ops(r, vec![md(DOC, sent)])
    }

    fn refused_ops(r: &mut Rdy, ops: Vec<Value>) -> RdyError {
        let token = briefing(r, &[DOC]);
        let (seq, before) = (r.read().seq(), text(r));
        let e = match send_in(r, "work", ops.clone(), None, Some(&token)) {
            Ok(w) => panic!("written: {w:?}\n{ops:?}"),
            Err(e) => e,
        };
        assert_eq!(r.read().seq(), seq, "{e:?}");
        assert_eq!(text(r), before, "{e:?}");
        e
    }

    /// The text would delete `id`, whose anchor it still has.
    fn keeps(r: &mut Rdy, sent: &str, id: &str) {
        let e = refused(r, sent);
        assert_eq!(e.code, "E_BAD_INPUT", "{e:?}\n{sent}");
        assert_eq!(
            e.message,
            format!("the text would delete {id}, but its anchor is still in the text"),
            "{sent}"
        );
        assert_eq!(e.fix, KEPT_FIX);
    }

    /// The ids the write reports as deleted.
    fn deleted(w: &WriteResult) -> Value {
        serde_json::to_value(w).unwrap()["markdown"]["deletes"].clone()
    }

    #[test]
    fn mdw4_the_reply_lists_the_changes() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let sent = edit(
            &sent,
            "`c-00001` It holds.",
            "New words, see [x](./other.md).",
        );
        let sent = edit(
            &sent,
            "Deep words.",
            "Deep words.\n\n`c-00001` It still holds.",
        );
        let sent = edit(&sent, "Intro words.", "Intro, changed.");
        let sent = edit(&sent, "`t-00001` **Ledger** — The record.\n\n", "");
        let sent = edit(
            &sent,
            "`tb-00001`",
            "`t-00001` **Ledger** — The record.\n\n`tb-00001`",
        );
        let line = 1 + sent[..sent.find("New words").unwrap()]
            .matches('\n')
            .count();
        let w = sent_ok(&mut r, &sent);
        let new = w.created.values().next().unwrap().clone();
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(
            v["markdown"],
            json!({
                "doc": DOC,
                "creates": [{"id": new, "type": "prose"}],
                "updates": ["p-00001", "c-00001"],
                "moves": ["c-00001", "tb-00001"],
                "deletes": ["c-00002"],
                "unmapped": [{"line": line, "kind": "link"}],
            }),
            "{sent}"
        );
        assert_eq!(children(&r, "s-00001"), [new.as_str(), "s-00002"]);
        assert_eq!(children(&r, "s-00002"), ["p-00002", "c-00001"]);
        assert_eq!(children(&r, "s-00003"), ["t-00001", "tb-00001"]);

        // the doc by its path, and its title first among the updates
        let sent = edit(&text(&r), "# Guide", "# Handbook");
        let token = briefing(&r, &[DOC]);
        let w = send_in(&mut r, "work", vec![md("guide", &sent)], None, Some(&token))
            .unwrap_or_else(|e| panic!("{e:?}"));
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v["markdown"]["doc"], DOC, "{v}");
        assert_eq!(v["markdown"]["updates"], json!([DOC]), "{v}");
        assert_eq!(v["markdown"]["creates"], json!([]), "{v}");

        // no other write has the field
        let w = put(
            &mut r,
            vec![json!({"op": "update", "id": "p-00001", "body": "Plain."})],
        );
        let v = serde_json::to_value(&w).unwrap();
        assert!(v.get("markdown").is_none(), "{v}");
    }

    #[test]
    fn mdw4_the_op_stands_alone() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "Deep words.", "Deeper words.");
        let other = json!({"op": "update", "id": "p-00001", "body": "Plain."});
        for ops in [
            vec![md(DOC, &sent), other.clone()],
            vec![other.clone(), md(DOC, &sent)],
            vec![md(DOC, &sent), md(DOC, &sent)],
        ] {
            let e = refused_ops(&mut r, ops);
            assert_eq!(e.code, "E_BAD_INPUT", "{e:?}");
            assert_eq!(e.message, "a markdown op is the only op of its write");
        }
        let e = parse_ops(vec![
            json!({"op": "markdown", "id": DOC, "markdown": "x", "markdwn": "y"}),
        ])
        .unwrap_err();
        assert_eq!(e.code, "E_BAD_INPUT");
        assert_eq!(e.message, "op 0: unknown field \"markdwn\"");
        assert!(e.fix.starts_with("did you mean \"markdown\"?"), "{e:?}");
        // the id names a doc
        for id in ["s-00001", "d-99999"] {
            let e = refused_ops(&mut r, vec![md(id, &sent)]);
            assert_eq!(e.code, "E_BAD_INPUT", "{e:?}");
            assert_eq!(e.message, format!("{id} is not a doc"));
        }
    }

    #[test]
    fn mdw4_no_change_is_refused() {
        let (_d, mut r) = guide();
        let read = text(&r);
        for sent in [read.clone(), read.replace('\n', "\r\n")] {
            let e = refused(&mut r, &sent);
            assert_eq!(e.code, "E_BAD_INPUT", "{e:?}");
            assert_eq!(
                e.message,
                format!("the markdown text changes nothing in doc {DOC}")
            );
            assert_eq!(
                e.fix,
                "send the read with your edit in it; this op never moves a decision, a question or another supporting block, so use a move op for that"
            );
        }
    }

    #[test]
    fn mdw4_the_briefing_covers_the_doc() {
        // a draft doc: the op needs it all the same
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "Deep words.", "Deeper words.");
        let e = send_with(&mut r, &sent, None).unwrap_err();
        assert_eq!(e.code, "E_BRIEF_REQUIRED", "{e:?}");
        assert_eq!(e.briefing.as_ref().unwrap()["ids"], json!([DOC, "p-00002"]));
        let other = briefing(&r, &["p-00001"]);
        let e = send_with(&mut r, &sent, Some(&other)).unwrap_err();
        assert_eq!(e.code, "E_BRIEF_REQUIRED", "{e:?}");
        assert!(e.message.contains(DOC), "{e:?}");
        let e = send_with(&mut r, &sent, Some("0123456789abcdef")).unwrap_err();
        assert_eq!(e.code, "E_BRIEF_STALE", "{e:?}");
        // a doc that moved since its briefing
        let old = briefing(&r, &[DOC]);
        put(
            &mut r,
            vec![json!({"op": "update", "id": DOC, "fields": {"title": "Manual"}})],
        );
        let sent = edit(&text(&r), "Deep words.", "Deeper words.");
        let e = send_with(&mut r, &sent, Some(&old)).unwrap_err();
        assert_eq!(e.code, "E_BRIEF_STALE", "{e:?}");
        let (_, token) = refusal_token(&r, e);
        let w = send_with(&mut r, &sent, Some(&token)).unwrap_or_else(|e| panic!("{e:?}"));
        let change = r.store().change(&w.change.parse().unwrap()).unwrap();
        assert_eq!(change.links.briefing.unwrap().to_string(), token);

        // on stable content the blocks the ops touch are covered too
        let t = briefing(&r, &[DOC]);
        let stable = json!({"op": "update", "id": DOC, "fields": {"lifecycle": "stable"}});
        send_in(&mut r, "work", vec![stable], None, Some(&t)).unwrap();
        let sent = edit(&text(&r), "It holds.", "It holds well.");
        let doc_only = briefing(&r, &[DOC]);
        let e = send_with(&mut r, &sent, Some(&doc_only)).unwrap_err();
        assert_eq!(e.code, "E_BRIEF_REQUIRED", "{e:?}");
        let (e, token) = refusal_token(&r, e);
        assert!(e.message.contains("c-00001"), "{e:?}");
        send_with(&mut r, &sent, Some(&token)).unwrap_or_else(|e| panic!("{e:?}"));
        // and the doc, when the cited briefing covers only those blocks
        let sent = edit(&text(&r), "It holds well.", "It holds.");
        let block_only = briefing(&r, &["c-00001"]);
        let e = send_with(&mut r, &sent, Some(&block_only)).unwrap_err();
        assert_eq!(e.code, "E_BRIEF_REQUIRED", "{e:?}");
        assert!(e.message.contains(DOC), "{e:?}");
    }

    /// The old text is refused, and refused again with the token its refusal gave.
    fn stale(r: &mut Rdy, sent: &str) {
        let before = text(r);
        let e = send_with(r, sent, None).unwrap_err();
        assert_eq!(e.code, "E_BRIEF_REQUIRED", "{e:?}");
        let (_, token) = refusal_token(r, e);
        let e = send_with(r, sent, Some(&token)).unwrap_err();
        assert_eq!(e.code, "E_STALE_BASE", "{e:?}");
        assert_eq!(
            e.message,
            format!("doc {DOC} is not as it was when this text was read")
        );
        assert_eq!(
            e.fix,
            "read the doc again with rdy_read in markdown format, and make the edit in that text"
        );
        assert_eq!(text(r), before);
    }

    #[test]
    fn mdw4_a_block_added_after_the_read_is_not_deleted() {
        let (_d, mut r) = guide();
        let read = text(&r);
        put(
            &mut r,
            vec![create("claim", "c-00009", "s-00001", json!({}), "Theirs.")],
        );
        stale(&mut r, &read);
        stale(&mut r, &edit(&read, "Deep words.", "Deeper words."));
        assert_eq!(block(&r, "c-00009").body, "Theirs.");
    }

    #[test]
    fn mdw4_a_block_edited_after_the_read_is_not_overwritten() {
        let (_d, mut r) = guide();
        let read = text(&r);
        put(
            &mut r,
            vec![json!({"op": "update", "id": "c-00001", "body": "Theirs."})],
        );
        stale(&mut r, &edit(&read, "It holds.", "Mine."));
        assert_eq!(block(&r, "c-00001").body, "Theirs.");

        // an anchor whose block another write deleted: the text is stale, not wrong
        let read = text(&r);
        put(&mut r, vec![json!({"op": "delete", "id": "c-00002"})]);
        stale(&mut r, &read);
    }

    #[test]
    fn mdw4_a_supporting_block_added_after_the_read_leaves_the_text_current() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "Deep words.", "Deeper words.");
        put(
            &mut r,
            vec![create(
                "question",
                "Q-00009",
                "s-00003",
                json!({"prompt": "Why?"}),
                "",
            )],
        );
        let w = sent_ok(&mut r, &sent);
        assert_eq!(deleted(&w), json!([]));
        assert_eq!(block(&r, "Q-00009").block_type, "question");
        assert_eq!(block(&r, "p-00002").body, "Deeper words.");
    }

    #[test]
    fn mdw4_a_read_of_another_scope_is_refused() {
        let (_d, mut r) = guide();
        land(&mut r, "work");
        let other = json!({"op": "update", "id": "c-00001", "body": "Theirs."});
        send_in(&mut r, "side", vec![other], None, None).unwrap();
        let side = {
            let read = r.read();
            let scope = Scope::View("side".into());
            let m = read.materialized(&scope).unwrap();
            let s = statuses(&read, &scope, &m);
            mw::render_doc(read.pack(), &m, &bid(DOC), &s)
        };
        stale(&mut r, &edit(&side, "Deep words.", "Deeper words."));
        // a view that holds the same content is the same read
        let sent = edit(&text(&r), "Deep words.", "Deeper words.");
        let token = briefing(&r, &[DOC]);
        send_in(&mut r, "third", vec![md(DOC, &sent)], None, Some(&token))
            .unwrap_or_else(|e| panic!("{e:?}"));
    }

    #[test]
    fn mdw4_a_linked_doc_is_read_only() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "Deep words.", "Deeper words.");
        put(
            &mut r,
            vec![
                json!({"op": "create", "type": "doc", "id": "d-00002", "fields": {"title": "Links", "doc_type": "page"}}),
                create(
                    "repo_link",
                    "rl-00001",
                    "d-00002",
                    json!({"alias": "core", "repo": "07".repeat(16), "profile": "pf-AGNT1"}),
                    "",
                ),
            ],
        );
        for id in ["core:d-00001", "core:guide"] {
            let e = refused_ops(&mut r, vec![md(id, &sent)]);
            assert_eq!(e.code, "E_FOREIGN_READ_ONLY", "{e:?}");
            assert!(e.message.starts_with(id), "{e:?}");
        }
    }

    #[test]
    fn mdw4_a_refusal_writes_nothing() {
        let (_d, mut r) = supported();
        let read = text(&r);
        let mark = &read[read.rfind("\n\n`/d-00001@").unwrap()..];
        // `refused` compares the log position and the read
        for sent in [
            edit(&read, mark, ""),
            edit(&read, "`c-00001`", "`c-99999`"),
            edit(&read, "We ship.", "We wait."),
            edit(&read, "Deep words.", "Deep words.\n\n`/p-00099`"),
            format!("{}{}", &read[..read.find("## Data").unwrap()], mark),
        ] {
            let e = refused(&mut r, &sent);
            assert_eq!(e.code, "E_BAD_INPUT", "{e:?}\n{sent}");
        }
    }

    #[test]
    fn mdw4_computed_ops_past_the_limit_are_refused() {
        assert_eq!(rdy_engine::MAX_OPS_PER_WRITE, 5_000);
        let (_d, mut r) = doc_of(vec![create("prose", "p-00001", DOC, json!({}), "Start.")]);
        let with = |r: &Rdy, n: usize| {
            let new: Vec<String> = (0..n).map(|i| format!("New {i}.")).collect();
            edit(
                &text(r),
                "Start.",
                &format!("Start.\n\n{}", new.join("\n\n")),
            )
        };
        let sent = with(&r, 5_001);
        let e = refused(&mut r, &sent);
        assert_eq!(e.code, "E_LIMIT", "{e:?}");
        assert_eq!(e.message, "5001 ops in one write; the limit is 5000");
        assert_eq!(
            e.fix,
            "change fewer blocks in one write, then read the doc again"
        );
        let sent = with(&r, 5_000);
        let w = sent_ok(&mut r, &sent);
        assert_eq!(w.created.len(), 5_000);
    }

    #[test]
    fn mdw4_a_stable_doc_needs_a_justification_as_before() {
        let (_d, mut r) = guide();
        let stable = json!({"op": "update", "id": DOC, "fields": {"lifecycle": "stable"}});
        let token = briefing(&r, &[DOC]);
        land(&mut r, "work");
        send_in(&mut r, "st", vec![stable], None, Some(&token)).unwrap();
        land(&mut r, "st");

        let unjustified = |r: &Rdy, view: &str| -> Vec<String> {
            r.read()
                .view_net_tensions(view)
                .unwrap()
                .iter()
                .filter(|t| t.kind == TensionKind::UnjustifiedChange)
                .map(|t| t.blocks()[0].to_string())
                .collect()
        };
        // canon's text, briefed in canon, which each new view starts from
        let read = {
            let read = r.read();
            let m = read.materialized(&Scope::Canon).unwrap();
            let s = statuses(&read, &Scope::Canon, &m);
            mw::render_doc(read.pack(), &m, &bid(DOC), &s)
        };
        let sent = edit(&read, "It holds.", "It holds well.");
        let token = {
            let cov = Coverage {
                ids: vec![DOC.into(), "c-00001".into()],
                path: None,
            };
            let b = r.read().brief(&Scope::Canon, &cov, None).unwrap();
            b.register(&r.briefs());
            b.base.token
        };
        send_in(&mut r, "bare", vec![md(DOC, &sent)], None, Some(&token))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(unjustified(&r, "bare"), ["c-00001"]);
        let editorial = Justification::Editorial {
            class: editorial_class("typo").unwrap(),
            reason: "spelling".into(),
        };
        let w = send_in(
            &mut r,
            "why",
            vec![md(DOC, &sent)],
            Some(editorial.clone()),
            Some(&token),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(unjustified(&r, "why"), Vec::<String>::new());
        let change = r.store().change(&w.change.parse().unwrap()).unwrap();
        assert_eq!(change.justification, Some(editorial));
    }

    #[test]
    fn mdw4_the_log_holds_ordinary_ops() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let sent = edit(&sent, "Deep words.", "Deeper words.\n\nNew words.");
        let w = sent_ok(&mut r, &sent);
        let change = r.store().change(&w.change.parse().unwrap()).unwrap();
        assert_eq!(
            (change.view.as_str(), change.message.as_str()),
            ("work", "markdown")
        );
        let ops: Vec<String> = change
            .ops
            .iter()
            .map(|op| match op {
                Op::Create { block } => format!("create {}", block.id),
                Op::Update { block, .. } => format!("update {}", block.id),
                Op::Delete { id, .. } => format!("delete {id}"),
            })
            .collect();
        let new = w.created.values().next().unwrap();
        assert_eq!(
            ops,
            [
                "update p-00002".to_string(),
                format!("create {new}"),
                "delete c-00002".to_string()
            ]
        );
    }

    #[test]
    fn mdw4_an_unclosed_fence_deletes_nothing() {
        let (_d, mut r) = guide();
        let read = text(&r);
        for fence in ["```\nSome code.", "~~~sh\nls"] {
            let sent = edit(&read, "`c-00001`", &format!("{fence}\n\n`c-00001`"));
            keeps(&mut r, &sent, "c-00001");
        }
    }

    #[test]
    fn mdw4_an_unclosed_comment_deletes_nothing() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002`", "<!--\n\nA note.\n\n`c-00002`");
        keeps(&mut r, &sent, "c-00002");
    }

    #[test]
    fn mdw4_a_lost_blank_line_deletes_nothing() {
        let (_d, mut r) = guide();
        let read = text(&r);
        // a lone CR ends a Markdown line too
        for line_break in ["\n", "\r"] {
            let sent = edit(
                &read,
                "`c-00002`",
                &format!("New words.{line_break}`c-00002`"),
            );
            keeps(&mut r, &sent, "c-00002");
        }
    }

    #[test]
    fn mdw4_a_bullet_or_emphasis_before_an_anchor_deletes_nothing() {
        let (_d, mut r) = guide();
        let read = text(&r);
        let line = "`c-00002` It also holds.";
        for before in [
            "- ",
            "* ",
            "+ ",
            "-",
            "1. ",
            "10) ",
            "- [ ] ",
            "- [x] ",
            "**",
            "*",
            "_",
            "__",
            "~~",
            "> ",
            "    ",
            "\t",
            " \t> - **",
            "- 1. > ",
        ] {
            let sent = edit(&read, line, &format!("{before}{line}"));
            keeps(&mut r, &sent, "c-00002");
        }
        for anchor in ["**``c-00002``**", "- ` c-00002 `", "- `c-00002`, so"] {
            let sent = edit(&read, "`c-00002`", anchor);
            keeps(&mut r, &sent, "c-00002");
        }
        // two lost anchors: the first in the doc is named
        let sent = edit(&read, line, &format!("- {line}"));
        let sent = edit(&sent, "`p-00001`", "- `p-00001`");
        keeps(&mut r, &sent, "p-00001");
    }

    #[test]
    fn mdw4_a_broken_section_heading_deletes_nothing() {
        let (_d, mut r) = guide();
        let read = text(&r);
        for heading in [
            "## Rules {#s-00001} now",
            "##Rules {#s-00001}",
            "Rules {#s-00001}",
            "## {#s-00001} Rules",
            "    ## Rules {#s-00001}",
        ] {
            let sent = edit(&read, "## Rules {#s-00001}", heading);
            keeps(&mut r, &sent, "s-00001");
        }
    }

    #[test]
    fn mdw4_an_anchor_taken_out_with_its_block_deletes_it() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let sent = edit(
            &sent,
            "### Details {#s-00002}\n\n`p-00002` Deep words.\n\n",
            "",
        );
        let w = sent_ok(&mut r, &sent);
        assert_eq!(deleted(&w), json!(["c-00002", "s-00002", "p-00002"]));
        assert_eq!(children(&r, "s-00001"), ["c-00001"]);
    }

    #[test]
    fn mdw4_an_id_inside_a_marked_block_does_not_stop_a_delete() {
        // a block whose end mark the read writes
        let (_d, mut r) = guide();
        put(
            &mut r,
            vec![json!({"op": "update", "id": "c-00001", "body": "It holds.\n\nStill."})],
        );
        let read = text(&r);
        assert!(read.contains("`/c-00001`"), "{read}");
        let sent = edit(&read, "`c-00002` It also holds.\n\n", "");
        let sent = edit(
            &sent,
            "Still.",
            "Still.\n\n- `c-00002` was here\n\n```\n`c-00002`\n```",
        );
        let w = sent_ok(&mut r, &sent);
        assert_eq!(deleted(&w), json!(["c-00002"]));

        // and one whose end mark the writer added
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let sent = edit(
            &sent,
            "Intro words.",
            "Intro words.\n\n- `c-00002` was here\n\n`/p-00001`",
        );
        let w = sent_ok(&mut r, &sent);
        assert_eq!(deleted(&w), json!(["c-00002"]));
        // the same line outside the marks stops it
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let sent = edit(
            &sent,
            "Intro words.",
            "Intro words.\n\n`/p-00001`\n\n- `c-00002` was here",
        );
        keeps(&mut r, &sent, "c-00002");
    }

    #[test]
    fn mdw4_the_other_kinds_anchor_form_does_not_stop_a_delete() {
        // a content block's id in a section's form
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let sent = edit(&sent, "Deep words.", "Deep words, see {#c-00002}.");
        let w = sent_ok(&mut r, &sent);
        assert_eq!(deleted(&w), json!(["c-00002"]));

        // a section's id in a content block's form
        let (_d, mut r) = guide();
        let sent = edit(
            &text(&r),
            "### Details {#s-00002}\n\n`p-00002` Deep words.\n\n",
            "- `s-00002` was here.\n\n",
        );
        let w = sent_ok(&mut r, &sent);
        assert_eq!(deleted(&w), json!(["s-00002", "p-00002"]));
    }

    #[test]
    fn mdw4_an_id_in_the_middle_of_a_line_does_not_stop_a_delete() {
        let (_d, mut r) = guide();
        let sent = edit(&text(&r), "`c-00002` It also holds.\n\n", "");
        let sent = edit(&sent, "Deep words.", "Deep words, not `c-00002`.");
        let w = sent_ok(&mut r, &sent);
        assert_eq!(deleted(&w), json!(["c-00002"]));
    }
}
