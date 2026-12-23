//! rdy_read markdown (md1) and its end marks (mdw1).
use rdy_engine::tool_reads::markdown::doc_digest;
use rdy_engine::*;
use rdy_mcp::tools::*;
use rdy_model::BlockId;
use rdy_qa::fixtures::*;
use rdy_qa::mcp::{McpClient, Reply};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Includes Review Focus 4: a table cell holding `|`, and a decision body of several lines.
#[test]
fn md1_markdown_carries_every_blocks_content_and_id() {
    let (_d, mut r) = project();
    let blob = r
        .store_mut()
        .put_blob(b"\x89PNG chart")
        .unwrap()
        .to_string();
    let res = write(&mut r, "work", json!([
        {"op": "create", "type": "folder", "id": "$f", "fields": {"name": "area"}},
        {"op": "create", "type": "doc", "id": "$d", "parent": "$f", "fields": {"title": "Wallets", "doc_type": "page"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}},
        {"op": "create", "type": "section", "id": "$sub", "parent": "$s", "fields": {"title": "Details"}},
        {"op": "create", "type": "term", "parent": "$sub", "fields": {"name": "Ledger"}, "body": "Balances."},
        {"op": "create", "type": "question", "parent": "$sub", "fields": {"prompt": "Who approves refunds?"}},
        {"op": "create", "type": "flow", "parent": "$sub", "fields": {"name": "Checkout", "steps": ["Open wallet", "Pay"]}},
        {"op": "create", "type": "table", "parent": "$sub", "fields": {"columns": ["Term", "Meaning"], "rows": [["Ledger", "Balances | net"]]}},
        {"op": "create", "type": "figure", "parent": "$sub", "fields": {"blob": blob, "media_type": "image/png", "alt": "chart"}},
        {"op": "create", "type": "figure", "parent": "$sub", "fields": {"blob": blob, "media_type": "image/png", "alt": "a]b\\c"}},
        {"op": "create", "type": "figure", "parent": "$sub", "fields": {"blob": blob, "media_type": "image/png", "alt": "x[y\nz"}},
        {"op": "create", "type": "code", "parent": "$sub", "fields": {"lang": "r`u st\nx"}, "body": "fn main() {}"},
        {"op": "create", "type": "code", "parent": "$sub", "fields": {"lang": "md"}, "body": "before\n```\nnot a fence end\n````\nafter"}
    ]))
    .unwrap();
    let sub = res.created["$sub"].clone();
    r.decide(
        &writer(),
        "work",
        DecisionInput {
            parent: sub.clone(),
            statement: "Refunds need approval".into(),
            options: vec!["Approver signs".into(), "Auto-approve".into()],
            body: "Line one.\nLine two.".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut st = McpState::new(std::sync::Arc::new(rdy_engine::engine::Local::new(r)));
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:qa", "role": "writer", "view": "work"}))
            .unwrap(),
    )
    .unwrap();
    let read = rdy_read(
        &mut st,
        serde_json::from_value(json!({"id": "area", "format": "markdown", "max_tokens": 50000}))
            .unwrap(),
    )
    .unwrap();
    let text = read["text"].as_str().unwrap();
    let id = |k: &str| res.created[k].to_string();
    for want in [
        format!("# area/ {{#{}}}", id("$f")),
        format!("# Wallets {{#{}}}", id("$d")),
        format!("## Terms {{#{}}}", id("$s")),
        format!("### Details {{#{}}}", id("$sub")),
        "**Ledger** — Balances.".to_string(),
        "**Question:** Who approves refunds?".to_string(),
        "**Flow: Checkout**".to_string(),
        "1. Open wallet\n2. Pay".to_string(),
        "| Term | Meaning |".to_string(),
        "| Ledger | Balances \\| net |".to_string(),
        format!("![chart](rdy-blob:{blob}) (image/png)"),
        "decision [proposed]: Refunds need approval".to_string(),
        "> - Approver signs\n> - Auto-approve".to_string(),
        "> Line one.\n> Line two.".to_string(),
    ] {
        assert!(text.contains(&want), "missing {want:?} in:\n{text}");
    }
    // a code body holding ``` lines stays inside a longer fence
    assert!(
        text.contains("`````md\nbefore\n```\nnot a fence end\n````\nafter\n`````"),
        "code fence in:\n{text}"
    );
    // `]` and `\` in alt text cannot end the image syntax early
    assert!(
        text.contains(&format!("![a\\]b\\\\c](rdy-blob:{blob}) (image/png)")),
        "alt escape in:\n{text}"
    );
    // `[` is escaped and a newline becomes a space
    assert!(
        text.contains(&format!("![x\\[y z](rdy-blob:{blob}) (image/png)")),
        "alt [ and newline in:\n{text}"
    );
    // a lang with a backtick or whitespace is cut down to a valid info string
    assert!(
        text.contains("```ru\nfn main() {}\n```"),
        "lang in:\n{text}"
    );
    let ids: Vec<String> = st
        .engine
        .read()
        .materialized(&Scope::View("work".into()))
        .unwrap()
        .ids()
        .map(|k| k.to_string())
        .collect();
    for b in ids {
        assert!(text.contains(&b), "block {b} has no id in:\n{text}");
    }
}

type Ids = BTreeMap<String, String>;

/// A project with `ops` written in view `work`, and a writer session in that view.
fn st_with(ops: Value) -> (tempfile::TempDir, McpState, Ids) {
    let (d, r) = project();
    st_on(d, r, ops)
}

/// [`st_with`] on the open project `r` in `d`.
fn st_on(d: tempfile::TempDir, mut r: Rdy, ops: Value) -> (tempfile::TempDir, McpState, Ids) {
    let ids = write(&mut r, "work", ops).unwrap().created.clone();
    let mut st = McpState::new(std::sync::Arc::new(rdy_engine::engine::Local::new(r)));
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:qa", "role": "writer", "view": "work"}))
            .unwrap(),
    )
    .unwrap();
    (d, st, ids)
}

fn read(st: &mut McpState, args: Value) -> Value {
    rdy_read(st, serde_json::from_value(args).unwrap()).unwrap()
}

/// The whole markdown read of `id` in one page.
fn markdown_of(st: &mut McpState, id: &str) -> String {
    let v = read(
        st,
        json!({"id": id, "format": "markdown", "max_tokens": 100_000}),
    );
    assert!(
        v.get("next").is_none() && v.get("truncated").is_none(),
        "{v}"
    );
    v["text"].as_str().unwrap().to_string()
}

/// The text before the doc end mark of `doc`, and the mark's digest.
fn split_doc_mark<'a>(text: &'a str, doc: &str) -> (&'a str, &'a str) {
    let (body, mark) = text
        .rsplit_once("\n\n")
        .unwrap_or_else(|| panic!("no mark in:\n{text}"));
    let hex = mark
        .strip_prefix(&format!("`/{doc}@"))
        .and_then(|m| m.strip_suffix('`'))
        .unwrap_or_else(|| panic!("the read does not end with the doc end mark:\n{text}"));
    assert!(
        hex.len() == 12 && hex.bytes().all(|b| b"0123456789abcdef".contains(&b)),
        "{hex}"
    );
    (body, hex)
}

/// Every end or cut mark line of `text`.
fn marks(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| l.starts_with("`/") || l.starts_with("`!"))
        .collect()
}

/// A doc `Guide` with one section `Rules` that holds `blocks`, each an op less its parent.
fn guide(blocks: &[Value]) -> Value {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Guide", "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}),
    ];
    for b in blocks {
        let mut op = b.clone();
        op["op"] = json!("create");
        op["parent"] = json!("$s");
        ops.push(op);
    }
    Value::Array(ops)
}

#[test]
fn mdw1_a_body_of_several_paragraphs_has_an_end_mark() {
    let (_d, mut st, c) = st_with(guide(&[
        json!({"type": "prose", "id": "$a", "body": "One.\n\nTwo."}),
        json!({"type": "prose", "id": "$b", "body": "Three."}),
    ]));
    let (d, s, a, b) = (&c["$d"], &c["$s"], &c["$a"], &c["$b"]);
    let text = markdown_of(&mut st, d);
    let (body, _) = split_doc_mark(&text, d);
    assert_eq!(
        body,
        format!(
            "# Guide {{#{d}}}\n\n## Rules {{#{s}}}\n\n`{a}` One.\n\nTwo.\n\n`/{a}`\n\n`{b}` Three."
        )
    );

    // every form that reads as several blocks, or as none, ends with its mark; so does a block
    // whose one block is still open where its text ends
    let (_d, mut st, c) = st_with(guide(&[
        json!({"type": "term", "id": "$term", "fields": {"name": "Ledger"}, "body": "Balances.\n\nNet."}),
        json!({"type": "flow", "id": "$flow", "fields": {"name": "Pay", "steps": ["Open", "Pay"]}}),
        json!({"type": "diagram", "id": "$diagram", "fields": {"lang": "mermaid", "alt": "Flow"}, "body": "graph TD\n  A-->B"}),
        json!({"type": "question", "id": "$question", "fields": {"prompt": "Who approves?"}, "body": "Two people asked."}),
        json!({"type": "prose", "id": "$rule", "body": "Above.\n\n---"}),
        json!({"type": "prose", "id": "$definition", "body": "See [x].\n\n[x]: https://example.com"}),
        json!({"type": "prose", "id": "$fence", "body": "```\nnever closed"}),
        json!({"type": "prose", "id": "$comment", "body": "<!-- never closed"}),
    ]));
    let text = markdown_of(&mut st, &c["$d"]);
    let (body, _) = split_doc_mark(&text, &c["$d"]);
    let want: Vec<String> = [
        "$term",
        "$flow",
        "$diagram",
        "$question",
        "$rule",
        "$definition",
        "$fence",
        "$comment",
    ]
    .iter()
    .map(|k| format!("`/{}`", c[*k]))
    .collect();
    assert_eq!(marks(body), want, "{text}");
    for mark in &want {
        assert!(body.contains(&format!("\n\n{mark}")), "{mark}:\n{text}");
    }
}

#[test]
fn mdw1_a_line_then_a_list_has_an_end_mark() {
    let (_d, mut st, c) = st_with(guide(&[
        json!({"type": "prose", "id": "$a", "body": "Steps:\n- one\n- two"}),
        json!({"type": "claim", "id": "$b", "body": "- one\n- two\nAfter a lazy line."}),
    ]));
    let (d, s, a, b) = (&c["$d"], &c["$s"], &c["$a"], &c["$b"]);
    let text = markdown_of(&mut st, d);
    let (body, _) = split_doc_mark(&text, d);
    assert_eq!(
        body,
        format!(
            "# Guide {{#{d}}}\n\n## Rules {{#{s}}}\n\n`{a}` Steps:\n- one\n- two\n\n`/{a}`\n\n`{b}` - one\n- two\nAfter a lazy line."
        )
    );
}

#[test]
fn mdw1_one_paragraph_has_none() {
    let (_d, mut st, c) = st_with(guide(&[
        json!({"type": "prose", "body": "One line\nand its next line."}),
        json!({"type": "prose", "body": "- a list\n  - nested\n\n- loose"}),
        json!({"type": "prose", "body": "> quoted\n>\n> twice"}),
        json!({"type": "prose", "body": "    indented code"}),
        json!({"type": "claim", "body": "A claim with a trailing break.\n"}),
        json!({"type": "term", "fields": {"name": "Ledger"}, "body": "Balances."}),
        json!({"type": "question", "fields": {"prompt": "Who approves?"}}),
        json!({"type": "code", "fields": {"lang": "rust"}, "body": "fn a() {}\n\nfn b() {}\n```"}),
        json!({"type": "table", "fields": {"columns": ["Term", "Meaning"], "rows": [["a|b", "two\nlines"]]}}),
        json!({"type": "decision", "fields": {"statement": "Keep a ledger.", "status": "proposed", "options": ["One", "Two"]}, "body": "Why.\n\nMore why."}),
    ]));
    let text = markdown_of(&mut st, &c["$d"]);
    let (body, _) = split_doc_mark(&text, &c["$d"]);
    assert_eq!(marks(body), Vec::<&str>::new(), "{text}");
}

#[test]
fn mdw1_content_after_a_subsection_closes_it() {
    let section = |id: &str, parent: &str| json!({"op": "create", "type": "section", "id": id, "parent": parent, "fields": {"title": &id[1..]}});
    let prose = |id: &str, parent: &str, body: &str| json!({"op": "create", "type": "prose", "id": id, "parent": parent, "body": body});
    let (_d, mut st, c) = st_with(json!([
        {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Guide", "doc_type": "page"}},
        section("$A", "$d"),
        prose("$x", "$A", "In A."),
        section("$B", "$A"),
        prose("$y", "$B", "In B.\n\nTwice."),
        // back in A after its subsection: B closes
        prose("$z", "$A", "In A again."),
        // a sibling section: its heading places it, so A needs no mark
        section("$C", "$d"),
        // a section with no content, then content of the doc: C closes
        prose("$w", "$d", "In the doc."),
        section("$E", "$d"),
        section("$F", "$E"),
        prose("$f", "$F", "In F."),
        // both close, the inner one first
        prose("$v", "$d", "In the doc again."),
        // the last block of the doc closes nothing: the doc's mark follows
        section("$G", "$d"),
        prose("$g", "$G", "In G.")
    ]));
    let d = &c["$d"];
    let text = markdown_of(&mut st, d);
    let (body, _) = split_doc_mark(&text, d);
    let h = |level: usize, k: &str| format!("{} {} {{#{}}}", "#".repeat(level), &k[1..], c[k]);
    let p = |k: &str, text: &str| format!("`{}` {text}", c[k]);
    let end = |k: &str| format!("`/{}`", c[k]);
    let want = [
        format!("# Guide {{#{d}}}"),
        h(2, "$A"),
        p("$x", "In A."),
        h(3, "$B"),
        p("$y", "In B.\n\nTwice."),
        end("$y"),
        end("$B"),
        p("$z", "In A again."),
        h(2, "$C"),
        end("$C"),
        p("$w", "In the doc."),
        h(2, "$E"),
        h(3, "$F"),
        p("$f", "In F."),
        end("$F"),
        end("$E"),
        p("$v", "In the doc again."),
        h(2, "$G"),
        p("$g", "In G."),
    ]
    .join("\n\n");
    assert_eq!(body, want);

    // a section read closes what closes inside it, never itself
    let v = read(
        &mut st,
        json!({"id": c["$A"], "format": "markdown", "max_tokens": 100_000}),
    );
    let text = v["text"].as_str().unwrap();
    assert_eq!(marks(text), [end("$y"), end("$B")], "{text}");
}

#[test]
fn mdw1_only_a_whole_doc_read_has_the_doc_end_mark() {
    let mut blocks: Vec<Value> = (0..30)
        .map(|i| json!({"type": "claim", "id": format!("$c{i}"), "body": format!("Claim number {i} holds.")}))
        .collect();
    blocks.push(json!({"type": "prose", "id": "$p", "body": "One.\n\nTwo."}));
    let mut ops = guide(&blocks).as_array().unwrap().clone();
    ops.insert(
        0,
        json!({"op": "create", "type": "folder", "id": "$f", "fields": {"name": "area"}}),
    );
    ops[1]["parent"] = json!("$f");
    let (_d, mut st, c) = st_with(Value::Array(ops));
    let (d, s, p) = (c["$d"].clone(), c["$s"].clone(), c["$p"].clone());
    let doc_mark = format!("`/{d}@");

    // a whole doc in one page: by id, by path, and in a folder that one page holds
    let whole = markdown_of(&mut st, &d);
    let (body, hex) = split_doc_mark(&whole, &d);
    assert!(!body.contains(&doc_mark), "{whole}");
    assert_eq!(markdown_of(&mut st, "area/guide"), whole);
    let folder = markdown_of(&mut st, "area");
    assert!(folder.ends_with(&format!("`/{d}@{hex}`")), "{folder}");

    // a pattern, a section, a section read by id and one block have none
    for args in [
        json!({"id": d, "format": "markdown", "pattern": "holds"}),
        json!({"id": d, "format": "markdown", "pattern": "/./"}),
        json!({"id": format!("{d}#rules"), "format": "markdown"}),
        json!({"id": s, "format": "markdown"}),
        json!({"id": p, "format": "markdown"}),
    ] {
        let mut args = args;
        args["max_tokens"] = json!(100_000);
        let v = read(&mut st, args);
        assert!(v.get("next").is_none(), "{v}");
        assert!(!v["text"].as_str().unwrap().contains(&doc_mark), "{v}");
    }

    // a content pin reads one stored block: its own end mark, never the doc's
    let pin = |st: &McpState, id: &str| {
        let read = st.engine.read();
        let hash = read
            .block(&Scope::View("work".into()), &BlockId::parse(id).unwrap())
            .unwrap()
            .content_hash_with(read.reader().tracking())
            .to_string();
        format!("{id}@{}", &hash[..16])
    };
    for (id, want) in [(&d, vec![]), (&p, vec![format!("`/{p}`")])] {
        let id = pin(&st, id);
        let v = read(
            &mut st,
            json!({"id": id, "format": "markdown", "max_tokens": 100_000}),
        );
        assert_eq!(marks(v["text"].as_str().unwrap()), want, "{v}");
    }

    // at every budget, a read either holds the whole doc in one page with its mark inside the
    // budget, or is paged and no page of it has the mark
    let (mut marked, mut paged, mut walked) = (0, 0, 0);
    for max in 200..10_000 {
        let mut v = read(
            &mut st,
            json!({"id": d, "format": "markdown", "max_tokens": max}),
        );
        let size = serde_json::to_string(&v).unwrap().len() / 4;
        assert!(size <= max, "{max}: {v}");
        if v.get("next").is_none() {
            assert_eq!(v["text"].as_str().unwrap(), whole, "{max}");
            marked += 1;
            if marked == 40 {
                break;
            }
            continue;
        }
        assert!(!v.to_string().contains(&doc_mark), "{max}: {v}");
        paged += 1;
        // follow some of the paged reads to their last page
        if max % 97 != 0 {
            continue;
        }
        while let Some(next) = v["next"].as_str().map(String::from) {
            v = read(&mut st, json!({"page": next, "max_tokens": max}));
            assert!(!v.to_string().contains(&doc_mark), "{max}: {v}");
        }
        walked += 1;
    }
    assert!(
        marked == 40 && paged > 0 && walked > 0,
        "{marked} {paged} {walked}"
    );
}

/// A pack that puts `note`, a doc asset in `rdy-standard`, in the supporting class.
const NOTE_PACK: &str = "\
name: notes
version: \"1\"
extends: rdy-standard
block_types:
  note: { prefix: n, traits: [informative], body: required, class: supporting }
";

#[test]
fn mdw1_the_digest_follows_content_and_order_only() {
    let (dir, r) = project();
    drop(r);
    std::fs::write(dir.path().join(".rdy/packs/notes.yaml"), NOTE_PACK).unwrap();
    std::fs::write(dir.path().join(".rdy.yaml"), "pack: notes\n").unwrap();
    let r = Rdy::open(dir.path()).unwrap();
    let (_d, mut st, c) = st_on(
        dir,
        r,
        guide(&[
            json!({"type": "claim", "id": "$a", "body": "First."}),
            json!({"type": "claim", "id": "$b", "body": "Second."}),
        ]),
    );
    let (d, s, a, b) = (
        c["$d"].clone(),
        c["$s"].clone(),
        c["$a"].clone(),
        c["$b"].clone(),
    );
    let digest = |st: &mut McpState| {
        let text = markdown_of(st, &d);
        let hex = split_doc_mark(&text, &d).1.to_string();
        // the one function a write compares with
        let read = st.engine.read();
        let m = read.materialized(&Scope::View("work".into())).unwrap();
        let doc = m.get(&BlockId::parse(&d).unwrap()).unwrap();
        assert_eq!(doc_digest(&m, read.pack(), doc), hex);
        hex
    };
    // the ids of the blocks that `op` created, by their placeholders
    let edit = |st: &McpState, op: Value| {
        st.engine
            .write(Box::new(move |r| {
                Ok(json!(write(r, "work", json!([op]))?.created))
            }))
            .unwrap()
    };
    let first = digest(&mut st);
    assert_eq!(digest(&mut st), first);

    // another doc changes nothing here
    edit(
        &st,
        json!({"op": "create", "type": "doc", "fields": {"title": "Other", "doc_type": "page"}}),
    );
    assert_eq!(digest(&mut st), first);

    // a supporting block is not in the digest, added, edited or moved: a question, a decision,
    // a rationale under it, and a type that only the pack puts in that class
    let made = edit(
        &st,
        json!({"op": "create", "type": "question", "id": "$q", "parent": s, "fields": {"prompt": "Who approves?"}}),
    );
    let q = made["$q"].as_str().unwrap().to_string();
    assert_eq!(digest(&mut st), first, "a new question");
    edit(
        &st,
        json!({"op": "update", "id": q, "fields": {"prompt": "Who signs?"}}),
    );
    assert_eq!(digest(&mut st), first, "an edited question");
    edit(
        &st,
        json!({"op": "move", "id": q, "parent": s, "before": a}),
    );
    assert_eq!(digest(&mut st), first, "a moved question");
    let made = edit(
        &st,
        json!({"op": "create", "type": "decision", "id": "$k", "parent": s, "fields": {"statement": "Keep a ledger.", "status": "proposed"}}),
    );
    assert_eq!(digest(&mut st), first, "a new decision");
    edit(
        &st,
        json!({"op": "create", "type": "rationale", "parent": made["$k"], "body": "Because."}),
    );
    assert_eq!(digest(&mut st), first, "a new rationale");
    let made = edit(
        &st,
        json!({"op": "create", "type": "note", "id": "$n", "parent": s, "body": "By the way."}),
    );
    assert_eq!(digest(&mut st), first, "a new note");
    edit(
        &st,
        json!({"op": "update", "id": made["$n"], "body": "Also."}),
    );
    assert_eq!(digest(&mut st), first, "an edited note");

    // a block's text, and its text back
    edit(
        &st,
        json!({"op": "update", "id": a, "body": "First, again."}),
    );
    let changed = digest(&mut st);
    assert_ne!(changed, first);
    edit(&st, json!({"op": "update", "id": a, "body": "First."}));
    assert_eq!(digest(&mut st), first);

    // order, a section's title, the doc's title and a new block
    edit(
        &st,
        json!({"op": "move", "id": b, "parent": s, "before": a}),
    );
    let moved = digest(&mut st);
    assert_ne!(moved, first);
    edit(
        &st,
        json!({"op": "update", "id": s, "fields": {"title": "Terms"}}),
    );
    let renamed = digest(&mut st);
    assert_ne!(renamed, moved);
    edit(
        &st,
        json!({"op": "update", "id": d, "fields": {"title": "Manual"}}),
    );
    let retitled = digest(&mut st);
    assert_ne!(retitled, renamed);
    edit(
        &st,
        json!({"op": "create", "type": "claim", "parent": s, "body": "Third."}),
    );
    let added = digest(&mut st);
    assert_ne!(added, retitled);
    // a content block that is gone
    edit(&st, json!({"op": "delete", "id": b}));
    assert_ne!(digest(&mut st), added);
}

#[test]
fn mdw1_compact_and_yaml_are_unchanged() {
    let (_d, mut st, c) = st_with(guide(&[
        json!({"type": "prose", "id": "$a", "body": "One.\n\nTwo."}),
    ]));
    let (d, s, a) = (&c["$d"], &c["$s"], &c["$a"]);
    let read_as = |st: &mut McpState, format: &str, max: usize| {
        read(st, json!({"id": d, "format": format, "max_tokens": max}))
    };
    let compact = read_as(&mut st, "compact", 100_000);
    assert_eq!(
        compact["text"],
        format!("{d} doc: Guide\n  {s} section: Rules\n    {a} prose: One."),
        "{compact}"
    );
    let yaml = read_as(&mut st, "yaml", 100_000);
    let m = st
        .engine
        .read()
        .materialized(&Scope::View("work".into()))
        .unwrap();
    let want: Vec<String> = [d, s, a]
        .iter()
        .map(|id| rdy_engine::block_to_yaml(m.get(&BlockId::parse(id).unwrap()).unwrap()))
        .collect();
    assert_eq!(yaml["text"], want.join("---\n"), "{yaml}");
    // a cut block of these formats gains no cut mark
    let (_d, mut st, c) = st_with(guide(&[
        json!({"type": "code", "id": "$k", "fields": {"lang": "text"}, "body": "line\n".repeat(400)}),
    ]));
    for format in ["compact", "yaml"] {
        let v = read(
            &mut st,
            json!({"id": c["$k"], "format": format, "max_tokens": 200}),
        );
        assert!(v.get("cut").is_some(), "{v}");
        assert_eq!(
            marks(v["text"].as_str().unwrap()),
            Vec::<&str>::new(),
            "{v}"
        );
    }
}

/// The fix of a text that holds only part of a doc (rule 1).
const READ_ONE_PAGE: &str = "read the whole doc in one page: call rdy_read with a larger max_tokens (the limit is 100000), then edit that text";

/// The real server on a fresh project, with a writer session in its own view, after the import
/// of `source` as the Markdown file `src/notes.md`, with the key of the imported doc.
fn imported(source: &str) -> (tempfile::TempDir, McpClient, String) {
    let (dir, r) = project();
    drop(r);
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/notes.md"), source).unwrap();
    let mut c = McpClient::start(dir.path());
    c.call(
        "rdy_session",
        json!({"actor": "agent:mdw5", "run": "r1", "role": "writer"}),
    )
    .ok();
    let v = c
        .call(
            "rdy_import",
            json!({"dir": "src", "view": "r1", "md": true}),
        )
        .ok();
    let key = v["files"][0]["doc_key"]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"))
        .to_string();
    (dir, c, key)
}

/// The imported doc's markdown read in one page.
fn served_markdown(c: &mut McpClient, key: &str) -> String {
    let v = c
        .call(
            "rdy_read",
            json!({"id": key, "format": "markdown", "max_tokens": 100_000}),
        )
        .ok();
    assert!(
        v.get("next").is_none() && v.get("truncated").is_none(),
        "{v}"
    );
    v["text"].as_str().unwrap().to_string()
}

/// The doc id of the title line of a markdown read.
fn doc_of(text: &str) -> String {
    let title = text.lines().next().unwrap();
    let (_, id) = title
        .rsplit_once("{#")
        .expect("an anchor on the title line");
    id.trim_end_matches('}').to_string()
}

/// The `markdown` write of `sent`, with a briefing of the doc.
fn send_markdown(c: &mut McpClient, doc: &str, sent: &str) -> Reply {
    let brief = c.call("rdy_brief", json!({"ids": [doc]})).ok();
    c.call(
        "rdy_write",
        json!({
            "ops": [{"op": "markdown", "id": doc, "markdown": sent}],
            "brief": brief["base"]["token"],
        }),
    )
}

#[test]
fn mdw5_read_edit_write_over_mcp() {
    let (_d, mut c, key) = imported(
        "First paragraph.\n\nSecond paragraph.\n\nThird paragraph.\n\nFourth paragraph.\n",
    );
    let text = served_markdown(&mut c, &key);
    let doc = doc_of(&text);
    // the line of the block with this text, and its id
    let entry = |words: &str| {
        let line = text.lines().find(|l| l.ends_with(words)).expect(words);
        let id = line.split('`').nth(1).expect("an anchor").to_string();
        (line.to_string(), id)
    };
    let (first, p1) = entry("First paragraph.");
    let (second, _) = entry("Second paragraph.");
    let (third, p3) = entry("Third paragraph.");
    let (fourth, p4) = entry("Fourth paragraph.");
    let edit = |text: &str, from: String, to: &str| {
        assert_eq!(text.matches(&from).count(), 1, "{from:?} in\n{text}");
        text.replacen(&from, to, 1)
    };
    // one deleted, one moved to the front, one changed and one new
    let sent = edit(&text, format!("{third}\n\n"), "");
    let sent = edit(&sent, format!("{fourth}\n\n"), "");
    let changed = first.replace("First paragraph.", "First paragraph, changed.");
    let sent = edit(
        &sent,
        first.clone(),
        &format!("{fourth}\n\n{changed}\n\nAdded paragraph."),
    );

    let v = send_markdown(&mut c, &doc, &sent).ok();
    let new = v["markdown"]["creates"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"))
        .to_string();
    assert_eq!(
        v["markdown"],
        json!({
            "doc": doc,
            "creates": [{"id": new, "type": "prose"}],
            "updates": [p1],
            "moves": [p4],
            "deletes": [p3],
            "unmapped": [],
        }),
        "{v}"
    );

    // the next read is the sent text, with the new block's anchor and a new doc end mark
    let next = served_markdown(&mut c, &key);
    let (body, hex) = split_doc_mark(&next, &doc);
    let (sent_body, sent_hex) = split_doc_mark(&sent, &doc);
    let added = "Added paragraph.";
    assert_eq!(
        body,
        sent_body.replace(added, &format!("`{new}` {added}")),
        "{next}"
    );
    assert!(body.contains(&format!("{changed}\n\n`{new}` {added}\n\n{second}")));
    assert_ne!(hex, sent_hex);
}

/// Every page of a paged read of a doc of thirty paragraphs, with the whole read.
fn paged() -> (tempfile::TempDir, McpClient, String, String, Vec<String>) {
    let source: String = (0..30)
        .map(|i| format!("Paragraph number {i} holds.\n\n"))
        .collect();
    let (dir, mut c, key) = imported(&source);
    let whole = served_markdown(&mut c, &key);
    let mut v = c
        .call(
            "rdy_read",
            json!({"id": key, "format": "markdown", "max_tokens": 300}),
        )
        .ok();
    let mut pages = vec![v["text"].as_str().unwrap().to_string()];
    while let Some(next) = v["next"].as_str().map(String::from) {
        v = c
            .call("rdy_read", json!({"page": next, "max_tokens": 300}))
            .ok();
        pages.push(v["text"].as_str().unwrap().to_string());
    }
    assert!(pages.len() > 2, "{pages:?}");
    (dir, c, key, whole, pages)
}

/// `sent` is refused as a partial read, and the store does not change.
fn refused_as_partial(c: &mut McpClient, key: &str, doc: &str, sent: &str) {
    let before = (served_markdown(c, key), c.call("rdy_log", json!({})).ok());
    let reply = send_markdown(c, doc, sent);
    let Reply::ToolError(e) = reply else {
        panic!("written: {reply:?}\n{sent}")
    };
    assert_eq!(
        (e["code"].as_str(), e["message"].as_str(), e["fix"].as_str()),
        (
            Some("E_BAD_INPUT"),
            Some(format!("the Markdown text does not end with the end mark of doc {doc}").as_str()),
            Some(READ_ONE_PAGE),
        ),
        "{e}\n{sent}"
    );
    assert_eq!(
        (served_markdown(c, key), c.call("rdy_log", json!({})).ok()),
        before
    );
}

#[test]
fn mdw5_joined_pages_are_refused() {
    let (_d, mut c, key, whole, pages) = paged();
    let doc = doc_of(&whole);
    let joined = pages.join("\n\n");
    // every block is there: only the doc end mark is missing
    assert_eq!(joined, split_doc_mark(&whole, &doc).0);
    let sent = joined.replace("number 3 holds", "number 3 stands");
    refused_as_partial(&mut c, &key, &doc, &sent);
}

#[test]
fn mdw5_one_page_alone_is_refused() {
    let (_d, mut c, key, whole, pages) = paged();
    let doc = doc_of(&whole);
    for page in [&pages[0], &pages[pages.len() - 1]] {
        refused_as_partial(&mut c, &key, &doc, page);
    }
}
