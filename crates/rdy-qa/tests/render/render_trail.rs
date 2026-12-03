//! The why trail (why1); no agents' panel (people1); the trail's cost and its equality with the
//! base computation.
use rdy_engine::reader::text::decision_statement_source;
use rdy_engine::testkit::{
    DENSE_BLOCKS_PER_DOC, DENSE_DECISIONS_PER_ENTITY, DENSE_DOCS, DENSE_ENTITIES, generate_dense,
};
use rdy_engine::{Rdy, Scope};
use rdy_graph::{DerivedStatus, EdgeKind, GoverningCache, GoverningStatuses};
use rdy_model::decision::{self, ANSWERS, REVOKES, SUPERSEDES};
use rdy_model::redaction::CONTENT_REMOVED;
use rdy_model::{Block, BlockId, FieldValue};
use rdy_qa::fixtures::{land, project, write, writer};
use rdy_qa::golden::*;
use rdy_render::trail_support::{BuiltPage, Event, Source, Trail, build};
use rdy_schema::Trait;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn trail_of(h: &str, anchor: &str) -> String {
    let i = h.find(&format!("id=\"{anchor}\"")).unwrap();
    let s = &h[i..];
    let j = s.find("<details class=\"why\">").unwrap();
    let k = s[j..].find("</details>").unwrap();
    s[j..j + k].to_string()
}

#[test]
fn why1_the_trail_reads_as_dated_plain_sentences_in_order() {
    let (_d, r, ids) = decided_site();
    let out = tempfile::tempdir().unwrap();
    // D4 is proposed, so it lives in the view `pending`, which canon cannot hold
    rdy_render::render_site(&r.read(), &Scope::View("pending".into()), out.path()).unwrap();
    let h = std::fs::read_to_string(out.path().join("ledgers.html")).unwrap();
    let t = trail_of(&h, "ledgers-are-atomic-when-settled");
    let items: Vec<&str> = t.split("<li").skip(1).collect();
    assert_eq!(items.len(), 6, "{t}");
    assert!(items[0].contains("<span class=\"trail-when\">23 June 2020</span><span class=\"trail-what\">Ruled: Ledgers are eventually consistent.</span>"), "{t}");
    assert!(items[1].contains("<span class=\"trail-when\">10 January 2021</span><span class=\"trail-what\">Set aside: Ledgers are optional. Options considered: optional and required.</span>"), "{t}");
    assert!(items[2].contains("<span class=\"trail-when\">8 February 2021</span><span class=\"trail-what\">Superseded: Ledgers are eventually consistent gave way to Ledgers are atomic.</span>"), "{t}");
    assert!(items[3].contains("<span class=\"trail-when\">8 February 2021</span><span class=\"trail-what\">Ruled: Ledgers are atomic.</span>"), "{t}");
    assert!(items[4].contains("class=\"open\"") && items[4].contains("<span class=\"trail-when\">Open</span><span class=\"trail-what\">Proposed: Ledgers may be sharded.</span>"), "{t}");
    assert!(items[5].contains("class=\"open\"") && items[5].contains("<span class=\"trail-when\">Open</span><span class=\"trail-what\">Question: Is a ledger a sequence?</span>"), "{t}");
    assert!(t.contains("data-rdy=\"trail\""));
    let _ = ids;
}

#[test]
fn why1_a_revocation_shows_its_reason_without_the_id_and_a_question_is_open() {
    let (_d, r, ids) = decided_site();
    let out = tempfile::tempdir().unwrap();
    rdy_render::render_site(&r.read(), &Scope::Canon, out.path()).unwrap();
    let h = std::fs::read_to_string(out.path().join("ledgers.html")).unwrap();
    let t = trail_of(&h, "balance");
    assert!(t.contains("<span class=\"trail-when\">1 March 2021</span><span class=\"trail-what\">Ruled: Balances round down.</span>"));
    assert!(t.contains("<span class=\"trail-when\">2 April 2021</span><span class=\"trail-what\">Withdrawn: Balances round half to even.</span>"), "{t}");
    assert!(
        !t.contains(&ids.d3.to_string()) && !t.contains("Revoke "),
        "{t}"
    );
    assert!(
        !trail_of(&h, "balance").contains("Question:"),
        "the question references R, not T"
    );
}

#[test]
fn why1_blocks_without_events_have_no_pill_and_nothing_shows_a_badge() {
    let (_d, r, _ids) = decided_site();
    let out = tempfile::tempdir().unwrap();
    rdy_render::render_site(&r.read(), &Scope::Canon, out.path()).unwrap();
    let h = std::fs::read_to_string(out.path().join("ledgers.html")).unwrap();
    // the lede has no wrapper, the section "Rules" has no decision: up to the next toolbar or
    // block is all either has
    let until_next = |anchor: &str| {
        let rest = &h[h.find(&format!("id=\"{anchor}\"")).unwrap()..];
        let skip = rest.find('>').unwrap_or(0); // past the element's own tag
        let end = ["class=\"tools\"", "data-rdy-block="]
            .iter()
            .filter_map(|m| rest[skip..].find(m))
            .min()
            .map_or(rest.len(), |e| e + skip);
        rest[..end].to_string()
    };
    let plain = until_next("plain-words");
    assert!(plain.contains("Plain words."), "{plain}");
    assert!(
        !until_next("rules").contains("class=\"why\""),
        "{}",
        until_next("rules")
    );
    assert!(!plain.contains("class=\"why\""));
    let seen = &h;
    assert!(
        !seen.contains("class=\"badge")
            && !seen.contains(">live<")
            && !seen.contains(">superseded<")
    );
}

/// Review Focus 5.
#[test]
fn why1_hostile_statements_are_escaped_in_the_trail() {
    let (_d, r) = hostile(); // its decision now affects the claim, so the trail renders the hostile statement
    let out = tempfile::tempdir().unwrap();
    rdy_render::render_site(&r.read(), &Scope::Canon, out.path()).unwrap();
    for p in pages(out.path()) {
        let h = std::fs::read_to_string(&p).unwrap();
        assert!(!h.contains("<script>alert(1)"), "{}", p.display());
    }
    // the claim's page holds its trail, and the trail holds the statement as text
    let h = std::fs::read_to_string(out.path().join("evil/page.html")).unwrap();
    let at = h
        .find("<details class=\"why\">")
        .expect("the governed claim has a Why trail");
    let trail = &h[at..at + h[at..].find("</details>").unwrap()];
    assert!(
        trail.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{trail}"
    );
}

/// A governed block whose statement ends in punctuation gets no second full stop, and a trail
/// that has events never shows an id (Review Focus 5's neighbour: dates and statements are scanned).
#[test]
fn why1_the_trail_shows_no_id_and_no_second_full_stop() {
    let (_d, r, ids) = decided_site();
    let out = tempfile::tempdir().unwrap();
    rdy_render::render_site(&r.read(), &Scope::Canon, out.path()).unwrap();
    let h = std::fs::read_to_string(out.path().join("ledgers.html")).unwrap();
    for anchor in ["ledgers-are-atomic-when-settled", "balance"] {
        let t = trail_of(&h, anchor);
        assert!(!t.contains("..") && !t.contains("?."), "{t}");
        for id in [
            &ids.d0,
            &ids.d1,
            &ids.d2,
            &ids.d3,
            &ids.d3_revoker,
            &ids.q,
            &ids.requirement,
        ] {
            assert!(!t.contains(&id.to_string()), "{id} in {t}");
        }
    }
}

/// FW-V1: no block carries a panel for agents; an id reaches a reader only inside a copied ref,
/// so outside the block's own attributes no id appears in the page.
#[test]
fn people1_no_block_has_an_agents_panel_and_ids_sit_only_in_attributes() {
    let (_d, r, ids) = decided_site();
    let out = tempfile::tempdir().unwrap();
    rdy_render::render_site(&r.read(), &Scope::Canon, out.path()).unwrap();
    let h = std::fs::read_to_string(out.path().join("ledgers.html")).unwrap();
    for gone in [
        "data-rdy=\"agents\"",
        "class=\"agents\"",
        "For agents",
        "<dt>Id</dt>",
        "<dt>Type</dt>",
        "<dt>Permalink</dt>",
        "Page data",
        "state-live",
    ] {
        assert!(!h.contains(gone), "{gone} is still on the page");
    }
    // the trail is the only opt-in panel, and it is a reader's
    assert!(h.contains(
        "<details class=\"why\"><summary>Why</summary><div class=\"why-body\" data-rdy=\"trail\">"
    ));
    let attrs = regex::Regex::new(
        r#" (data-rdy-block|data-ref-head|data-ref)="[^"]*"|<span id="[^"]*" class="id-anchor""#,
    )
    .unwrap();
    let rest = attrs.replace_all(&h, "");
    for id in [
        &ids.requirement,
        &ids.term,
        &ids.d0,
        &ids.d1,
        &ids.d2,
        &ids.d3,
        &ids.d3_revoker,
        &ids.q,
    ] {
        assert!(
            !rest.contains(&id.to_string()),
            "{id} appears outside the copied-ref attributes"
        );
    }
    assert!(h.contains("class=\"tool copy-link\" data-href=\"#ledgers-are-atomic-when-settled\" aria-label=\"Copy link to this block\""));
}

/// The trail computation as it was before the direct routes and the per-build caches, kept here
/// as the oracle: it splits the full governing query, scans the affects edges of every
/// entity-only decision for the closing line, and derives every event afresh.
mod base {
    use super::*;

    /// `(when, sort_key, text, open)` of an [`Event`].
    pub type Line = (String, Option<String>, String, bool);

    pub fn line(e: &Event) -> Line {
        (e.when.clone(), e.sort_key.clone(), e.text.clone(), e.open)
    }

    pub struct Of {
        /// The decisions that reach the block directly.
        pub direct: BTreeSet<BlockId>,
        /// The decisions that are rows of the trail.
        pub rows: BTreeSet<BlockId>,
        pub events: Vec<Line>,
        pub through: String,
    }

    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];

    fn date_parts(at: &str) -> Option<(u32, usize, u32)> {
        let b = at.as_bytes();
        let digits = |r: std::ops::Range<usize>| {
            b.get(r)
                .filter(|s| s.iter().all(u8::is_ascii_digit))
                .and_then(|s| std::str::from_utf8(s).ok())
                .and_then(|s| s.parse::<u32>().ok())
        };
        if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let (y, m, d) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
        ((1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m as usize, d))
    }

    fn display_date(at: Option<&str>) -> String {
        match at.and_then(date_parts) {
            Some((y, m, d)) => format!("{d} {} {y}", MONTHS[m - 1]),
            None => "Undated".to_string(),
        }
    }

    fn day_key(at: Option<&str>) -> Option<String> {
        at.and_then(date_parts)
            .map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}"))
    }

    fn list_and(items: &[String]) -> String {
        match items {
            [] => String::new(),
            [one] => one.clone(),
            [init @ .., last] => format!("{} and {last}", init.join(", ")),
        }
    }

    fn stop(raw: &str) -> &'static str {
        if raw.trim_end().ends_with(['.', '!', '?']) {
            ""
        } else {
            "."
        }
    }

    type Key = (u8, String, u8, String, String);

    struct Cx<'a, 'p>(&'a BuiltPage<'p>);

    impl Cx<'_, '_> {
        fn decision(&self, id: &BlockId) -> Option<&Block> {
            self.0
                .m
                .get(id)
                .filter(|b| b.block_type == decision::DECISION)
        }

        fn links_out(&self, id: &BlockId, kind: &str) -> bool {
            self.0
                .g
                .outgoing(id)
                .iter()
                .any(|e| matches!(&e.kind, EdgeKind::Link(n) if n == kind))
        }

        fn statement(&self, d: &Block) -> String {
            decision_statement_source(d, self.links_out(&d.id, REVOKES))
        }

        fn html(&self, of: &Block, raw: &str) -> String {
            rdy_render::inline::spans_html(
                raw,
                &rdy_render::inline::Ctx {
                    link: self.0.link,
                    doc_page: &(self.0.doc_page)(&of.id),
                    unavailable: self.0.unavailable,
                    local_link: self.0.local_link,
                },
            )
        }

        fn part(&self, part: &str) -> String {
            match self.0.local_link {
                None => rdy_render::escape(part),
                Some(_) => (self.0.words)(part),
            }
        }

        fn options(&self, d: &Block) -> Vec<String> {
            match d.fields.get("options") {
                Some(FieldValue::List(l)) => l
                    .iter()
                    .filter_map(|v| match v {
                        FieldValue::Str(s) if !s.is_empty() => Some(self.html(d, s)),
                        _ => None,
                    })
                    .collect(),
                _ => vec![],
            }
        }

        fn is_entity(&self, id: &BlockId) -> bool {
            self.0.m.get(id).is_some_and(|e| {
                self.0
                    .pack
                    .block_types
                    .get(&e.block_type)
                    .is_some_and(|t| t.traits.contains(&Trait::Defines))
            })
        }

        fn governing(
            &self,
            b: &Block,
            cache: &mut GoverningCache,
        ) -> (BTreeSet<BlockId>, BTreeSet<BlockId>) {
            let (mut direct, mut through) = (BTreeSet::new(), BTreeSet::new());
            for r in self.0.g.governing_routes(
                &b.id,
                GoverningStatuses::All,
                |id| self.is_entity(id),
                cache,
            ) {
                if self.decision(&r.decision).is_none() {
                    continue;
                }
                match r.entity {
                    Some(_) => through.insert(r.decision),
                    None => direct.insert(r.decision),
                };
            }
            (direct, through)
        }

        fn through_line(&self, b: &Block, through: &BTreeSet<BlockId>) -> String {
            let affected: BTreeSet<&BlockId> = through
                .iter()
                .flat_map(|d| self.0.g.outgoing(d))
                .filter(|e| matches!(&e.kind, EdgeKind::Link(n) if n == decision::AFFECTS))
                .map(|e| &e.to)
                .collect();
            let described: BTreeSet<&BlockId> = self
                .0
                .g
                .outgoing(&b.id)
                .iter()
                .filter(|e| matches!(&e.kind, EdgeKind::Link(n) if n == decision::DESCRIBES))
                .map(|e| &e.to)
                .filter(|e| affected.contains(e) && self.is_entity(e))
                .collect();
            let mut named: Vec<(String, &BlockId, String)> = described
                .into_iter()
                .filter_map(|e| (self.0.link)(e).filter(|l| !l.dropped).map(|l| (l, e)))
                .map(|(l, e)| (l.label.clone(), e, (self.0.anchor)(&l)))
                .collect();
            if named.is_empty() {
                return String::new();
            }
            named.sort();
            let names: Vec<String> = named.into_iter().map(|(_, _, a)| a).collect();
            let list = match names.len() {
                n if n > 5 => format!("{} and {} more", names[..5].join(", "), n - 5),
                _ => list_and(&names),
            };
            format!("Also decided about: {list}.")
        }

        fn chain(&self, start: BTreeSet<BlockId>) -> BTreeSet<BlockId> {
            let mut seen = start.clone();
            let mut todo: Vec<BlockId> = start.into_iter().collect();
            while let Some(id) = todo.pop() {
                if seen.len() > self.0.m.len() {
                    break;
                }
                let near = self
                    .0
                    .g
                    .outgoing(&id)
                    .iter()
                    .map(|e| (&e.kind, &e.to))
                    .chain(self.0.g.incoming(&id).iter().map(|e| (&e.kind, &e.from)));
                for (kind, other) in near {
                    if matches!(kind, EdgeKind::Link(n) if n == SUPERSEDES || n == REVOKES)
                        && self.decision(other).is_some()
                        && seen.insert(other.clone())
                    {
                        todo.push(other.clone());
                    }
                }
            }
            seen
        }

        fn dated(
            &self,
            at: Option<&str>,
            rank: u8,
            id: &BlockId,
            detail: &str,
            text: String,
        ) -> (Key, Line) {
            let day = day_key(at);
            (
                (
                    0,
                    day.clone().unwrap_or_else(|| "9999-99-99".into()),
                    rank,
                    id.to_string(),
                    detail.to_string(),
                ),
                (display_date(at), day, text, false),
            )
        }

        fn events_of(&self, id: &BlockId, out: &mut BTreeMap<Key, Line>) {
            let (Some(d), Some(status)) = (self.decision(id), self.0.g.status(id)) else {
                return;
            };
            let raw = self.statement(d);
            let said = self.html(d, &raw);
            let at = |d: &Block| d.field_str("decided_at").map(str::to_string);
            let mut put = |(k, e): (Key, Line)| {
                out.insert(k, e);
            };
            match &status {
                DerivedStatus::Proposed => put((
                    (1, String::new(), 0, id.to_string(), String::new()),
                    (
                        "Open".into(),
                        None,
                        format!("Proposed: {said}{}", stop(&raw)),
                        true,
                    ),
                )),
                DerivedStatus::Rejected => {
                    let options = self.options(d);
                    let tail = if options.is_empty() {
                        String::new()
                    } else {
                        format!(" Options considered: {}.", list_and(&options))
                    };
                    put(self.dated(
                        at(d).as_deref(),
                        1,
                        id,
                        "",
                        format!("Set aside: {said}{}{tail}", stop(&raw)),
                    ));
                }
                _ => {
                    if !self.links_out(id, REVOKES) {
                        put(self.dated(
                            at(d).as_deref(),
                            1,
                            id,
                            "",
                            format!("Ruled: {said}{}", stop(&raw)),
                        ));
                    }
                    match &status {
                        DerivedStatus::Superseded { by } => {
                            for y in by.iter().filter_map(|y| self.decision(y)) {
                                let new = self.statement(y);
                                put(self.dated(
                                    at(y).as_deref(),
                                    0,
                                    id,
                                    &y.id.to_string(),
                                    format!(
                                        "Superseded: {said} gave way to {}{}",
                                        self.html(y, &new),
                                        stop(&new)
                                    ),
                                ));
                            }
                        }
                        DerivedStatus::PartiallySuperseded { by, parts } => {
                            for (y, part) in by.iter().zip(parts) {
                                let Some(y) = self.decision(y) else { continue };
                                let new = self.statement(y);
                                put(self.dated(
                                    at(y).as_deref(),
                                    0,
                                    id,
                                    &format!("{}/{part}", y.id),
                                    format!(
                                        "Partly superseded ({}): {}{}",
                                        self.part(part),
                                        self.html(y, &new),
                                        stop(&new)
                                    ),
                                ));
                            }
                        }
                        DerivedStatus::Revoked { by } => {
                            for y in by.iter().filter_map(|y| self.decision(y)) {
                                let reason = self.statement(y);
                                put(self.dated(
                                    at(y).as_deref(),
                                    0,
                                    id,
                                    &y.id.to_string(),
                                    format!(
                                        "Withdrawn: {}{}",
                                        self.html(y, &reason),
                                        stop(&reason)
                                    ),
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    pub fn for_block(b: &Block, page: &BuiltPage, cache: &mut GoverningCache) -> Of {
        let cx = Cx(page);
        let mut events: BTreeMap<Key, Line> = BTreeMap::new();
        let (direct, through) = cx.governing(b, cache);
        let rows = cx.chain(direct.clone());
        for id in &rows {
            cx.events_of(id, &mut events);
        }
        let through: BTreeSet<BlockId> = through.difference(&rows).cloned().collect();
        for e in page.g.incoming(&b.id) {
            if e.kind != EdgeKind::References {
                continue;
            }
            let Some(q) = page
                .m
                .get(&e.from)
                .filter(|q| q.block_type == decision::QUESTION)
            else {
                continue;
            };
            let answered = page
                .g
                .incoming(&q.id)
                .iter()
                .any(|a| matches!(&a.kind, EdgeKind::Link(n) if n == ANSWERS));
            if answered {
                continue;
            }
            events.insert(
                (2, String::new(), 0, q.id.to_string(), String::new()),
                (
                    "Open".into(),
                    None,
                    format!(
                        "Question: {}",
                        match q.is_redacted() {
                            true => CONTENT_REMOVED.to_string(),
                            false => cx.html(q, q.field_str("prompt").unwrap_or("")),
                        }
                    ),
                    true,
                ),
            );
        }
        Of {
            direct,
            rows,
            events: events.into_values().collect(),
            through: cx.through_line(b, &through),
        }
    }
}

/// What one build's trails held, as the base computation reads them.
#[derive(Default)]
struct Seen {
    /// Blocks with a trail event, and with a closing line.
    with_events: usize,
    with_through: usize,
    /// The decisions that are a row of some trail, and how often a decision is a row.
    rows: BTreeSet<BlockId>,
    row_uses: usize,
    /// The status derivations the build counted.
    derivations: usize,
}

/// Builds the pages of `source` as a render does and compares every block's trail with the base
/// computation.
fn equals_base(r: &Rdy, source: Source) -> Seen {
    let mut seen = Seen::default();
    let mut cache = GoverningCache::default();
    let derivations = build(&r.read(), source, |page: &BuiltPage| {
        for (id, got) in page.trails {
            let b = page.m.get(id).expect("the item's block");
            let got: &Trail = got;
            let lines: Vec<base::Line> = got.events.iter().map(base::line).collect();
            if !page.trail_on || page.pack.is_presentational(&b.block_type) {
                assert!(lines.is_empty() && got.through.is_empty(), "{id}");
                continue;
            }
            let want = base::for_block(b, page, &mut cache);
            let direct: BTreeSet<BlockId> = page
                .g
                .direct_governing_routes(id, GoverningStatuses::All)
                .into_iter()
                .map(|r| r.decision)
                .filter(|d| {
                    page.m
                        .get(d)
                        .is_some_and(|d| d.block_type == decision::DECISION)
                })
                .collect();
            assert_eq!(direct, want.direct, "{id} on {}", page.url);
            assert_eq!(lines, want.events, "{id} on {}", page.url);
            assert_eq!(got.through, want.through, "{id} on {}", page.url);
            seen.with_events += usize::from(!want.events.is_empty());
            seen.with_through += usize::from(!want.through.is_empty());
            seen.row_uses += want.rows.len();
            seen.rows.extend(want.rows);
        }
    })
    .expect("the build");
    seen.derivations = derivations;
    seen
}

fn dense() -> (tempfile::TempDir, Rdy) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("dense");
    std::fs::create_dir_all(&proj).expect("mkdir");
    generate_dense(
        &proj,
        DENSE_DOCS,
        DENSE_BLOCKS_PER_DOC,
        DENSE_ENTITIES,
        DENSE_DECISIONS_PER_ENTITY,
    );
    let r = Rdy::open(&proj).expect("open");
    (tmp, r)
}

/// The direct1 fixtures: a doc without sections (with a question), and a doc whose note follows
/// its one section. Neither holds a decision, so a decision and a question about the first doc's
/// term are added.
fn direct1() -> (tempfile::TempDir, Rdy) {
    let (d, mut r) = tiny();
    let w = write(&mut r, "work", json!([
        {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Flat", "name": "flat", "doc_type": "page"}},
        {"op": "create", "type": "prose", "parent": "$d", "body": "Everything here sits *directly* in the doc."},
        {"op": "create", "type": "term", "id": "$t", "parent": "$d", "fields": {"name": "Ledger"}, "body": "Where balances come from."},
        {"op": "create", "type": "question", "parent": "$d", "fields": {"prompt": "Is a flat doc enough?"}},
        {"op": "create", "type": "doc", "id": "$e", "fields": {"title": "One", "name": "one", "doc_type": "overview"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$e", "fields": {"title": "Only"}},
        {"op": "create", "type": "prose", "parent": "$s", "body": "The first paragraph."},
        {"op": "create", "type": "note", "parent": "$e", "body": "A trailing note."}
    ]))
    .expect("the direct1 fixture");
    let (section, term) = (w.created["$s"].clone(), w.created["$t"].clone());
    write(&mut r, "work", json!([
        {"op": "create", "type": "question", "parent": section, "fields": {"prompt": "Is a ledger flat?"}, "body": format!("See {{{{{term}}}}}.")}
    ]))
    .expect("the question");
    decide(&mut r, &section, "Ledgers stay flat.", &[&term], &[]);
    land(&mut r, "work").expect("land");
    (d, r)
}

fn decide(r: &mut Rdy, parent: &str, statement: &str, affects: &[&str], depends_on: &[&str]) {
    r.decide(
        &writer(),
        "work",
        rdy_engine::DecisionInput {
            parent: parent.into(),
            statement: statement.into(),
            affects: affects.iter().map(|s| s.to_string()).collect(),
            depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("decide {statement}: {e}"));
}

/// The rf7 fixtures: claims that describe entities that decisions affect.
fn rf7_ops() -> (tempfile::TempDir, Rdy) {
    let (d, mut r) = project();
    let w = write(&mut r, "work", json!([
        {"op": "create", "type": "doc", "id": "$o", "fields": {"name": "ops", "title": "Ops", "doc_type": "overview"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$o", "fields": {"title": "Ledger"}},
        {"op": "create", "type": "entity", "id": "$e1", "parent": "$s", "fields": {"name": "Ledger service"}},
        {"op": "create", "type": "entity", "id": "$e2", "parent": "$s", "fields": {"name": "Billing service"}},
        {"op": "create", "type": "entity", "id": "$e3", "parent": "$s", "fields": {"name": "Audit service"}},
        {"op": "create", "type": "claim", "parent": "$s", "body": "Entries are append-only.",
         "links": {"describes": [{"target": "$e1"}, {"target": "$e3"}]}},
        {"op": "create", "type": "claim", "parent": "$s", "body": "Billing runs nightly.",
         "links": {"describes": [{"target": "$e2"}]}},
        {"op": "create", "type": "claim", "parent": "$s", "body": "Nothing links this claim."},
        {"op": "create", "type": "finding", "id": "$f", "parent": "$s",
         "fields": {"statement": "A finding.", "evidence": [{"quote": "A quote."}]}}
    ]))
    .expect("the rf7 fixture");
    let id = |k: &str| w.created[k].clone();
    decide(
        &mut r,
        &id("$s"),
        "Ledger entries are never rewritten.",
        &[&id("$e1"), &id("$e3")],
        &[&id("$f")],
    );
    decide(&mut r, &id("$s"), "Billing is nightly.", &[&id("$e2")], &[]);
    decide(&mut r, &id("$s"), "Home-only ruling.", &[], &[]);
    land(&mut r, "work").expect("land");
    (d, r)
}

/// The rf7 profile fixture: a guide that two profiles show a trail for and one does not, whose
/// claim describes a selected entity and a held-back one.
fn rf7_guide() -> (tempfile::TempDir, Rdy) {
    let (dir, mut r) = tiny();
    let w = write(&mut r, "work", json!([
        {"op": "create", "type": "folder", "id": "$g", "fields": {"name": "guide", "title": "Guide", "description": "Guide folder."}},
        {"op": "create", "type": "doc", "id": "$intro", "parent": "$g", "fields": {"name": "intro", "title": "Intro page", "doc_type": "page"}},
        {"op": "create", "type": "section", "id": "$is", "parent": "$intro", "fields": {"title": "Intro section"}},
        {"op": "create", "type": "entity", "id": "$ge", "parent": "$is", "fields": {"name": EVIL}},
        {"op": "create", "type": "doc", "id": "$secret", "fields": {"name": "secret", "title": "Secret page", "doc_type": "page"}},
        {"op": "create", "type": "section", "id": "$ss", "parent": "$secret", "fields": {"title": "Secret section"}},
        {"op": "create", "type": "entity", "id": "$se", "parent": "$ss", "fields": {"name": "Secret entity"}},
        {"op": "create", "type": "claim", "parent": "$is", "body": "Guide words.",
         "links": {"describes": [{"target": "$ge"}, {"target": "$se"}]}}
    ]))
    .expect("the guide");
    let id = |k: &str| w.created[k].clone();
    decide(&mut r, &id("$is"), EVIL, &[&id("$ge")], &[]);
    decide(&mut r, &id("$ss"), "A secret ruling.", &[&id("$ge")], &[]);
    decide(
        &mut r,
        &id("$is"),
        "Crosses the selection.",
        &[&id("$se")],
        &[],
    );
    land(&mut r, "work").expect("land");
    let admin = write(&mut r, "admin", json!([
        {"op": "create", "type": "doc", "id": "$a", "fields": {"name": "admin", "title": "Admin page", "doc_type": "page"}}
    ]))
    .expect("the admin doc")
    .created["$a"]
        .clone();
    let profile = |key: &str, audience: &str, extra: Value| {
        let mut fields = json!({"key": key, "title": format!("{key} profile"),
            "description": format!("About {key}."), "audience": audience,
            "select": [id("$g")]});
        for (k, v) in extra.as_object().expect("a map") {
            fields[k] = v.clone();
        }
        json!({"op": "create", "type": "publication_profile", "id": format!("${key}"),
            "parent": admin, "fields": fields})
    };
    write(
        &mut r,
        "admin",
        json!([
            profile("orgguide", "org", json!({})),
            profile("pubtrail", "public", json!({"trail": true})),
            profile("pubguide", "public", json!({}))
        ]),
    )
    .expect("the profiles");
    land(&mut r, "admin").expect("land the profiles");
    (dir, r)
}

#[test]
fn r6602_direct_trail_rows_equal_the_base_rows() {
    let (_a, r) = dense();
    let s = equals_base(&r, Source::Scope(&Scope::Canon));
    assert!(s.with_events > 100, "{}", s.with_events);
    assert!(s.with_through > 2_000, "{}", s.with_through);

    // why1: dated, superseded, revoked, rejected and proposed decisions, and an open question
    let (_b, r, _ids) = decided_site();
    for scope in [Scope::Canon, Scope::View("pending".into())] {
        let s = equals_base(&r, Source::Scope(&scope));
        assert!(s.with_events > 0, "{scope:?}");
    }
    let (_c, r) = hostile();
    assert!(equals_base(&r, Source::Scope(&Scope::Canon)).with_events > 0);

    let (_d, r) = direct1();
    assert!(equals_base(&r, Source::Scope(&Scope::Canon)).with_events > 0);

    let (_e, r) = rf7_ops();
    let s = equals_base(&r, Source::Scope(&Scope::Canon));
    assert!(s.with_events > 0 && s.with_through > 0);
    let (_f, r) = rf7_guide();
    let s = equals_base(&r, Source::Scope(&Scope::Canon));
    assert!(s.with_events > 0 && s.with_through > 0);
    for key in ["orgguide", "pubtrail"] {
        let s = equals_base(&r, Source::Profile(key));
        assert!(s.with_events > 0 && s.with_through > 0, "{key}");
    }
    let s = equals_base(&r, Source::Profile("pubguide"));
    assert_eq!((s.with_events, s.with_through), (0, 0), "no trail");
}

/// One build derives a decision's status once, however many trails and pages make it a row.
#[test]
fn r6602_status_runs_once_per_decision_per_build() {
    let (_a, r) = dense();
    let s = equals_base(&r, Source::Scope(&Scope::Canon));
    assert!(
        s.row_uses > s.rows.len(),
        "the fixture repeats decisions: {} uses of {}",
        s.row_uses,
        s.rows.len()
    );
    assert_eq!(s.derivations, s.rows.len());

    // two pages hold the same decision: still one derivation
    let (_b, mut r) = project();
    let w = write(&mut r, "work", json!([
        {"op": "create", "type": "doc", "id": "$a", "fields": {"name": "a", "title": "A", "doc_type": "page"}},
        {"op": "create", "type": "claim", "id": "$ca", "parent": "$a", "body": "Intro."},
        {"op": "create", "type": "claim", "id": "$x", "parent": "$a", "body": "One."},
        {"op": "create", "type": "doc", "id": "$b", "fields": {"name": "b", "title": "B", "doc_type": "page"}},
        {"op": "create", "type": "claim", "parent": "$b", "body": "Intro too."},
        {"op": "create", "type": "claim", "id": "$y", "parent": "$b", "body": "Two."}
    ]))
    .expect("two pages");
    let id = |k: &str| w.created[k].clone();
    decide(
        &mut r,
        &id("$a"),
        "Both are kept.",
        &[&id("$x"), &id("$y")],
        &[],
    );
    land(&mut r, "work").expect("land");
    let s = equals_base(&r, Source::Scope(&Scope::Canon));
    assert_eq!((s.row_uses, s.rows.len(), s.derivations), (2, 1, 1));
}
