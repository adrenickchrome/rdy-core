//! bpag1: a cut briefing carries per-doc counts and a cursor; paging through it shows every entry
//! once; a page over a briefing that moved is stale (FW-LP4).
use rdy_engine::*;
use rdy_model::{BlockId, Change, Link, Op, Provenance, Role};
use rdy_qa::daemon::Served;
use rdy_qa::fixtures::*;
use rdy_qa::mcp::McpClient;
use serde_json::{Value, json};

/// The token budget the cut briefings are made at: the coverage section (never cut) takes about
/// 300 tokens of it, and 60 dependents still do not fit.
const BUDGET: usize = 1200;

/// Doc `hub` with claim H; doc `many` with `n` claims that each reference H; landed.
fn hub(r: &mut Rdy, n: usize) -> (BlockId, BlockId) {
    let w = write(r, "work", json!([
        {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "hub", "title": "Hub", "doc_type": "overview"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "S"}},
        {"op": "create", "type": "claim", "id": "$h", "parent": "$s", "body": "H holds."}
    ]))
    .unwrap();
    let (hub_doc, h) = (w.created["$d"].clone(), w.created["$h"].clone());
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$m", "fields": {"name": "many", "title": "Many", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$ms", "parent": "$m", "fields": {"title": "S"}}),
    ];
    for i in 0..n {
        ops.push(json!({"op": "create", "type": "claim", "parent": "$ms", "body": format!("Claim {i} cites {{{{{h}}}}}.")}));
    }
    write(r, "work", Value::Array(ops)).unwrap();
    land(r, "work").unwrap();
    (
        BlockId::parse(&hub_doc).unwrap(),
        BlockId::parse(&h).unwrap(),
    )
}

/// rf9: `n` sources, in doc `refs`, that H reflects: the sources are written in view `work`, H gets
/// its `reflects` link in a typed store commit, and the view lands. Returns the sources.
fn reflect_sources(r: &mut Rdy, h: &BlockId, n: usize) -> Vec<BlockId> {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$r", "fields": {"name": "refs", "title": "Refs", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$rs", "parent": "$r", "fields": {"title": "Sources"}}),
    ];
    for i in 0..n {
        ops.push(json!({"op": "create", "type": "source", "id": format!("$s{i}"), "parent": "$rs",
            "fields": {"title": format!("Source {i}"), "kind": "spec", "locator": format!("loc-{i}")}, "body": format!("Source {i}.")}));
    }
    let w = write(r, "work", Value::Array(ops)).unwrap();
    let sources: Vec<BlockId> = (0..n)
        .map(|i| BlockId::parse(&w.created[&format!("$s{i}")]).unwrap())
        .collect();
    let scope = Scope::View("work".into());
    let mut next = r.read().block(&scope, h).unwrap();
    let base = next.version_hash();
    let tracking = std::sync::Arc::clone(r.read().reader().tracking());
    for s in &sources {
        let pin = r
            .read()
            .block(&scope, s)
            .unwrap()
            .content_hash_with(&tracking);
        next.pins.insert(s.clone(), pin);
    }
    next.links.insert(
        "reflects".into(),
        sources
            .iter()
            .map(|s| Link {
                target: s.clone(),
                part: None,
            })
            .collect(),
    );
    let deps = r.read().included("work").to_vec();
    r.store_mut()
        .commit_to_view(
            "work",
            Change {
                view: "work".into(),
                ops: vec![Op::Update { base, block: next }],
                deps,
                provenance: Provenance {
                    actor: "human:qa".into(),
                    run: None,
                    role: Role::Writer,
                    at_ms: 5,
                },
                justification: None,
                message: String::new(),
                links: Default::default(),
                read_identity: None,
            },
        )
        .unwrap();
    r.invalidate();
    land(r, "work").unwrap();
    sources
}

fn cov(h: &BlockId) -> Coverage {
    Coverage {
        ids: vec![h.to_string()],
        path: None,
    }
}

/// nb7: `n` claims beside H in its section, landed: H's section neighbors.
fn siblings(r: &mut Rdy, h: &BlockId, n: usize) {
    let parent = r
        .read()
        .block(&Scope::Canon, h)
        .unwrap()
        .parent
        .unwrap()
        .to_string();
    let ops: Vec<Value> = (0..n)
        .map(|i| json!({"op": "create", "type": "claim", "parent": parent, "body": format!("Sibling {i} of H.")}))
        .collect();
    write(r, "work", Value::Array(ops)).unwrap();
    land(r, "work").unwrap();
}

#[test]
fn bpag1_a_cut_briefing_carries_a_cursor_and_per_doc_counts() {
    let (_d, mut r) = project();
    let (hub_doc, h) = hub(&mut r, 60);
    let b = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    assert!(b.truncated && b.next.is_some(), "{:?}", b.next);
    assert_eq!(b.docs.len(), 1, "{:?}", b.docs);
    let d = &b.docs[0];
    assert_eq!(
        (d.doc.as_str(), d.title.as_str(), d.blocks),
        (hub_doc.to_string().as_str(), "Hub", 1)
    );
    assert_eq!((d.dependents, d.will_go_stale), (60, 60));
    let full = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(100_000))
        .unwrap();
    assert!(!full.truncated && full.next.is_none() && full.docs.is_empty());
    // nb7: the cursor holds one offset per paged section, neighbors among them, and the
    // neighbor counts are the whole briefing's on the cut page too
    let cursor = b.next.as_ref().unwrap();
    let offsets = cursor.split(':').nth(1).unwrap().split(',').count();
    assert_eq!(offsets, rdy_engine::brief::PAGE_SECTIONS.len());
    assert_eq!(rdy_engine::brief::PAGE_SECTIONS.len(), 13);
    assert_eq!(b.neighbors_by_doc, full.neighbors_by_doc);
}

#[test]
fn bpag1_paging_through_shows_every_entry_once() {
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    reflect_sources(&mut r, &h, 3);
    siblings(&mut r, &h, 12);
    let full = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(100_000))
        .unwrap();
    let first = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    first.register(&r.briefs());
    let (mut deps, mut stale) = (first.dependents.clone(), first.will_go_stale.clone());
    let mut sources = first.sources.clone();
    let mut neighbors = first.neighbors.clone();
    let mut next = first.next.clone();
    let mut pages = 1;
    while let Some(cursor) = next {
        let p = r
            .read()
            .brief_page(&Scope::Canon, &r.briefs(), &cursor, Some(BUDGET))
            .unwrap();
        assert_eq!(p.base.token, first.base.token);
        deps.extend(p.dependents.clone());
        stale.extend(p.will_go_stale.clone());
        sources.extend(p.sources.clone());
        neighbors.extend(p.neighbors.clone());
        assert_eq!(p.neighbors_by_doc, full.neighbors_by_doc);
        next = p.next.clone();
        pages += 1;
        assert!(pages < 100, "paging does not end");
    }
    assert!(pages > 1);
    assert_eq!(deps, full.dependents);
    assert_eq!(stale, full.will_go_stale);
    // nb7: the neighbors are a paged section too, each shown once
    assert_eq!(full.neighbors.len(), 12);
    assert_eq!(neighbors, full.neighbors);
    // rf9: the sources H reflects are a paged section too, each shown once
    assert_eq!(full.sources.len(), 3);
    assert_eq!(sources, full.sources);
}

#[test]
fn bpag1_paging_ends_even_when_the_budget_fits_nothing() {
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 8);
    let full = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(100_000))
        .unwrap();
    let first = r.read().brief(&Scope::Canon, &cov(&h), Some(1)).unwrap();
    first.register(&r.briefs());
    let (mut deps, mut next, mut pages) = (first.dependents.clone(), first.next.clone(), 1);
    while let Some(cursor) = next {
        let p = r
            .read()
            .brief_page(&Scope::Canon, &r.briefs(), &cursor, Some(1))
            .unwrap();
        deps.extend(p.dependents.clone());
        next = p.next.clone();
        pages += 1;
        assert!(pages < 100, "paging does not end");
    }
    assert_eq!(deps, full.dependents);
}

#[test]
fn bpag1_a_page_of_a_briefing_that_moved_is_stale() {
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    let first = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    first.register(&r.briefs());
    let cursor = first.next.clone().unwrap();
    write(
        &mut r,
        "work",
        json!([{"op": "update", "id": h.to_string(), "body": "H, changed."}]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    let e = r
        .read()
        .brief_page(&Scope::Canon, &r.briefs(), &cursor, Some(BUDGET))
        .unwrap_err();
    assert_eq!(e.code, E_PAGE_STALE, "{e}");
    let unknown = format!("{}:0,0,0,0,0,0,0,0,0,0,0", "0".repeat(64));
    let e = r
        .read()
        .brief_page(&Scope::Canon, &r.briefs(), &unknown, None)
        .unwrap_err();
    assert_eq!(e.code, E_PAGE_STALE, "{e}");
    let e = r
        .read()
        .brief_page(&Scope::Canon, &r.briefs(), "nonsense", None)
        .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT, "{e}");
}

#[test]
fn bpag1_rdy_brief_pages_over_mcp_and_page_stands_alone() {
    let s = Served::new();
    let h = {
        let mut r = Rdy::open(s.dir.path()).unwrap();
        let (_doc, h) = hub(&mut r, 60);
        r.close().unwrap();
        h
    };
    let mut c = McpClient::start_proxy(&s);
    let r = c.call(
        "rdy_session",
        json!({"actor": "agent:p", "run": "p1", "role": "writer"}),
    );
    assert!(r.code().is_none());
    let b = c
        .call(
            "rdy_brief",
            json!({"ids": [h.to_string()], "scope": "canon", "max_tokens": BUDGET}),
        )
        .ok();
    let cursor = b["next"].as_str().unwrap().to_string();
    let p = c
        .call(
            "rdy_brief",
            json!({"page": cursor, "scope": "canon", "max_tokens": BUDGET}),
        )
        .ok();
    assert_eq!(p["base"]["token"], b["base"]["token"]);
    let e = c.call("rdy_brief", json!({"page": cursor, "ids": [h.to_string()]}));
    assert_eq!(e.code(), Some("E_BAD_INPUT"));
    // the description is full help's (D-6XAC2: the listing shows a caption)
    let tools = c.full_tools();
    let d = tools.iter().find(|t| t["name"] == "rdy_brief").unwrap()["description"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(d.contains("page: <next>"), "{d}");
    drop(c);
    s.stop();
}

#[test]
fn bpag1_a_page_after_a_new_dependent_landed_is_stale() {
    // the token covers only the covered blocks and their outgoing suspect-link targets, so a new
    // dependent of H leaves it as it was; the entries it sorts among still shifted
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    let first = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    first.register(&r.briefs());
    let cursor = first.next.clone().unwrap();
    write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$e", "fields": {"name": "extra", "title": "Extra", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$es", "parent": "$e", "fields": {"title": "S"}},
            {"op": "create", "type": "claim", "parent": "$es", "body": format!("A late claim cites {{{{{h}}}}}.")}
        ]),
    )
    .unwrap();
    land(&mut r, "work").unwrap();
    let again = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    assert_eq!(again.base.token, first.base.token, "the token did not move");
    let e = r
        .read()
        .brief_page(&Scope::Canon, &r.briefs(), &cursor, Some(BUDGET))
        .unwrap_err();
    assert_eq!(e.code, E_PAGE_STALE, "{e}");
}

#[test]
fn bpag1_an_offset_past_the_end_of_its_section_is_stale_not_malformed() {
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    let first = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    first.register(&r.briefs());
    let cursor = first.next.clone().unwrap();
    // the same cursor, digest kept, with the dependents offset far past the 60 entries there are
    let (token, rest) = cursor.split_once(':').unwrap();
    let (offsets, digest) = rest.split_once(':').unwrap();
    let parts: Vec<String> = offsets.split(',').map(str::to_string).collect();
    assert_eq!(parts.len(), rdy_engine::brief::PAGE_SECTIONS.len());
    // the dependents offset, then the sources offset (a section of its own), then the
    // neighbors offset (nb7)
    for at in [1, 5, 10] {
        let mut forged_parts = parts.clone();
        forged_parts[at] = "100000".to_string();
        let forged = format!("{token}:{}:{digest}", forged_parts.join(","));
        let e = r
            .read()
            .brief_page(&Scope::Canon, &r.briefs(), &forged, Some(BUDGET))
            .unwrap_err();
        assert_eq!(e.code, E_PAGE_STALE, "offset {at}: {e}");
    }
    // a cursor without its digest is malformed, not stale
    let e = r
        .read()
        .brief_page(
            &Scope::Canon,
            &r.briefs(),
            &format!("{token}:{offsets}"),
            Some(BUDGET),
        )
        .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT, "{e}");
}

/// How many detail entries a briefing shows, over every paged section.
fn shown(b: &Briefing) -> usize {
    b.governs.len()
        + b.dependents.len()
        + b.lineage.len()
        + b.will_go_stale.len()
        + b.suspects.len()
        + b.sources.len()
        + b.inflight.views.len()
        + b.inflight.proposals.len()
        + b.inflight.intents.len()
        + b.inflight.tensions.len()
        + b.neighbors.len()
        + b.vector_neighbors.len()
        + b.base.blocks.len()
}

fn json_tokens(b: &Briefing) -> usize {
    serde_json::to_string(b).unwrap().len() / 4
}

#[test]
fn bfit1_a_cut_briefing_with_its_cursor_fits_every_budget() {
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    reflect_sources(&mut r, &h, 3);
    siblings(&mut r, &h, 12);
    let wide = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    wide.register(&r.briefs());
    let cursor = wide
        .next
        .clone()
        .expect("60 dependents do not fit the budget");
    for max in 1..=1500 {
        let b = r.read().brief(&Scope::Canon, &cov(&h), Some(max)).unwrap();
        assert!(
            json_tokens(&b) <= max || shown(&b) == 0,
            "brief at {max}: {} tokens with {} entries shown, next {:?}",
            json_tokens(&b),
            shown(&b),
            b.next
        );
        let p = r
            .read()
            .brief_page(&Scope::Canon, &r.briefs(), &cursor, Some(max))
            .unwrap();
        assert!(
            json_tokens(&p) <= max || shown(&p) <= 1,
            "page at {max}: {} tokens with {} entries shown, next {:?}",
            json_tokens(&p),
            shown(&p),
            p.next
        );
    }
}

/// A canon briefing of H (60 dependents) cut to `BUDGET` tokens and registered, with view `other`'s
/// unlanded write to H listed in its `inflight.views`.
fn listed_other(r: &mut Rdy, h: &BlockId) -> Briefing {
    write(
        r,
        "other",
        json!([{"op": "update", "id": h.to_string(), "body": "H, in other."}]),
    )
    .unwrap();
    let first = r
        .read()
        .brief(&Scope::Canon, &cov(h), Some(BUDGET))
        .unwrap();
    first.register(&r.briefs());
    assert!(first.next.is_some(), "60 dependents do not fit the budget");
    assert_eq!(
        first
            .inflight
            .views
            .iter()
            .map(|v| v.view.as_str())
            .collect::<Vec<_>>(),
        vec!["other"]
    );
    first
}

/// Pages from `cursor` to the end; every page is served.
fn page_to_end(r: &Rdy, scope: &Scope, cursor: String) -> usize {
    let (mut next, mut pages) = (Some(cursor), 0);
    while let Some(c) = next {
        let p = r
            .read()
            .brief_page(scope, &r.briefs(), &c, Some(BUDGET))
            .unwrap_or_else(|e| panic!("page {pages}: {e}"));
        next = p.next.clone();
        pages += 1;
        assert!(pages < 100, "paging does not end");
    }
    pages
}

#[test]
fn bpag1_a_listed_views_write_to_an_uncovered_block_keeps_the_cursor_valid() {
    // inflight is advice: a write by a view it lists moves that view's last_write, which must
    // not refuse a page of a briefing whose covered blocks, dependents and the rest did not move
    let (_d, mut r) = project();
    let (hub_doc, h) = hub(&mut r, 60);
    let first = listed_other(&mut r, &h);
    let before = r.read().view_head("other").unwrap().last_write_ms;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // writes until the view's last write moved (one write may land in the same millisecond)
    while r.read().view_head("other").unwrap().last_write_ms == before {
        assert!(
            std::time::Instant::now() < deadline,
            "last_write never moved"
        );
        write(
            &mut r,
            "other",
            json!([{"op": "update", "id": hub_doc.to_string(), "fields": {"title": "Hub, in other."}}]),
        )
        .unwrap();
    }
    let again = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    assert_ne!(
        again.inflight.views[0].last_write_ms,
        first.inflight.views[0].last_write_ms
    );
    assert!(page_to_end(&r, &Scope::Canon, first.next.clone().unwrap()) > 1);
}

#[test]
fn bpag1_a_view_that_starts_changing_a_covered_block_keeps_the_cursor_valid() {
    // an unlanded write to H in another view changes no canon entry: the page is served, and
    // the new inflight entry may shift an advisory page
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    let first = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(BUDGET))
        .unwrap();
    first.register(&r.briefs());
    assert!(first.inflight.views.is_empty());
    write(
        &mut r,
        "late",
        json!([{"op": "update", "id": h.to_string(), "body": "H, in late."}]),
    )
    .unwrap();
    assert!(page_to_end(&r, &Scope::Canon, first.next.clone().unwrap()) > 1);
}

#[test]
fn bpag1_an_inflight_list_that_shrank_is_clamped_not_stale() {
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    let first = listed_other(&mut r, &h);
    // the first page showed the one inflight view: its cursor's inflight.views offset is 1
    let (_token, rest) = first.next.as_deref().unwrap().split_once(':').unwrap();
    let offsets: Vec<&str> = rest.split(':').next().unwrap().split(',').collect();
    assert_eq!(offsets[6], "1", "{rest}");
    r.view_close(&writer(), &["other".to_string()], "done")
        .unwrap();
    assert!(page_to_end(&r, &Scope::Canon, first.next.clone().unwrap()) > 1);
}

#[test]
fn bpag1_a_page_in_another_scope_is_bad_input_naming_both() {
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 60);
    // view other changed H, so its briefing of H differs from canon's
    let first = listed_other(&mut r, &h);
    let e = r
        .read()
        .brief_page(
            &Scope::View("other".into()),
            &r.briefs(),
            first.next.as_deref().unwrap(),
            Some(BUDGET),
        )
        .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT, "{e}");
    assert!(
        e.message.contains("canon") && e.message.contains("view:other"),
        "{e}"
    );
    assert!(e.fix.contains("canon"), "{e}");
    // the same cursor in its own scope is served
    assert!(page_to_end(&r, &Scope::Canon, first.next.clone().unwrap()) > 1);
}

#[test]
fn bpag1_a_briefing_is_cut_only_when_the_whole_does_not_fit() {
    // per-doc counts belong to a cut briefing: they never make a briefing that fits whole cut
    let (_d, mut r) = project();
    let (_hub_doc, h) = hub(&mut r, 3);
    let full = r
        .read()
        .brief(&Scope::Canon, &cov(&h), Some(100_000))
        .unwrap();
    assert!(!full.truncated && full.docs.is_empty());
    let whole = json_tokens(&full);
    for max in 1..=whole + 300 {
        let b = r.read().brief(&Scope::Canon, &cov(&h), Some(max)).unwrap();
        assert_eq!(b.truncated, whole > max, "at {max} (whole {whole})");
        assert_eq!(!b.docs.is_empty(), b.truncated, "at {max}");
    }
}
