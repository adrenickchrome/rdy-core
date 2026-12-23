//! The Markdown converter (D-XR09R, D-19BZD, D-H5MKZ): bounded path-and-byte input to prepared
//! folders, docs and blocks, with the `unmapped` report. Pure: no filesystem, store or transport.
use rdy_engine::markdown_import::{
    self as mi, MarkdownFile, Prepared, PreparedContent, PreparedDoc, Target, Text, UnmappedKind,
};
use rdy_model::{RefMode, ref_spans};
use rdy_schema::{Pack, PackSet};

fn pack() -> Pack {
    PackSet::with_builtin().resolve("rdy-standard").unwrap()
}

fn md(path: &str, text: &str) -> MarkdownFile {
    MarkdownFile {
        path: path.to_string(),
        bytes: text.as_bytes().to_vec(),
    }
}

fn convert(files: &[MarkdownFile]) -> Prepared {
    mi::convert(&pack(), &[], files).unwrap()
}

/// A text with each ref written as `{{<doc path>}}` or `{{<doc path>@<block index>}}`.
fn show(p: &Prepared, t: &Text) -> String {
    t.render(&|tg: &Target| match tg.block {
        None => p.docs[tg.doc].path.clone(),
        Some(b) => format!("{}@{b}", p.docs[tg.doc].path),
    })
}

fn doc<'a>(p: &'a Prepared, path: &str) -> &'a PreparedDoc {
    p.docs
        .iter()
        .find(|d| d.path == path)
        .unwrap_or_else(|| panic!("no doc {path}"))
}

/// One line per block: index, type, parent (`-` for the doc) and content.
fn outline(p: &Prepared, path: &str) -> Vec<String> {
    let d = doc(p, path);
    d.blocks
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let parent = b.parent.map_or("-".to_string(), |x| x.to_string());
            let content = match &b.content {
                PreparedContent::Section { title } => show(p, title),
                PreparedContent::Prose { body } => show(p, body),
                PreparedContent::Code { lang, body } => {
                    format!("[{}] {body}", lang.as_deref().unwrap_or(""))
                }
                PreparedContent::Table { columns, rows } => {
                    let cells = |r: &[Text]| r.iter().map(|c| show(p, c)).collect::<Vec<_>>();
                    let mut parts = vec![cells(columns).join(" | ")];
                    parts.extend(rows.iter().map(|r| cells(r).join(" | ")));
                    parts.join(" // ")
                }
            };
            format!("{i} {} <{parent}> {content}", b.content.block_type())
        })
        .collect()
}

fn rows(p: &Prepared) -> Vec<(String, usize, &'static str)> {
    p.unmapped
        .iter()
        .map(|u| (u.path.clone(), u.line, u.kind.as_str()))
        .collect()
}

fn row(path: &str, line: usize, kind: &'static str) -> (String, usize, &'static str) {
    (path.to_string(), line, kind)
}

fn limit_message(bound: &str, limit: usize) -> String {
    format!("Markdown import exceeds {bound}: {limit}")
}

fn assert_limit(r: Result<Prepared, rdy_engine::RdyError>, bound: &str, limit: usize) {
    let e = r.expect_err("a bound refuses");
    assert_eq!(e.code, "E_LIMIT", "{e:?}");
    assert_eq!(e.message, limit_message(bound, limit));
    assert_eq!(e.fix, "split the source into smaller import directories");
}

#[test]
fn m4bc2_structure_code_lists_and_tables_map_without_inference() {
    let setup = "Intro before any heading.\n\
        \n\
        # Setup Guide\n\
        \n\
        Para one with *emphasis* and `code`.\n\
        \n\
        ### Skipped level\n\
        \n\
        - item one\n  - nested item\n    1. deep\n- item two\n\
        \n\
        ## Second\n\
        \n\
        ```rust\nfn main() {}\n```\n\
        \n    indented code\n\
        \n\
        | Name | Value |\n|------|-------|\n| `a`  | **b** |\n| c    |\n\
        \n\
        > quoted\n> still quoted\n\
        \n\
        Decision: we accepted X. Author: Alice\n";
    let files = [
        md("guide/setup.md", setup),
        md("crlf.md", "# Café ☕\r\n\r\nLine one\r\nline two\r\n"),
        md("guide/deep/x.md", "just text\n"),
        md("guide/Über Uns.md", "über\n"),
        md("guide/notes.md", "n1\n"),
        md("guide/notes.markdown", "n2\n"),
        md("cr.md", "# Old Mac\rline one\rline two\r"),
    ];
    let p = mi::convert(&pack(), &["empty".to_string()], &files).unwrap();
    assert_eq!(
        outline(&p, "guide/setup.md"),
        vec![
            "0 prose <-> Intro before any heading.",
            "1 section <-> Setup Guide",
            "2 prose <1> Para one with *emphasis* and `code`.",
            // a skipped level needs no synthetic section
            "3 section <1> Skipped level",
            "4 prose <3> - item one\n  - nested item\n    1. deep\n- item two",
            "5 section <1> Second",
            "6 code <5> [rust] fn main() {}",
            "7 code <5> [] indented code",
            "8 table <5> Name | Value // `a` | **b** // c | ",
            "9 prose <5> > quoted\n> still quoted",
            // no decision, status or author is inferred from the words
            "10 prose <5> Decision: we accepted X. Author: Alice",
        ]
    );
    let setup_doc = doc(&p, "guide/setup.md");
    assert_eq!(show(&p, &setup_doc.title), "Setup Guide");
    assert_eq!(setup_doc.name, "setup");
    assert_eq!(setup_doc.doc_type, "overview");
    // CR LF reads as LF; Unicode stays as written
    assert_eq!(
        outline(&p, "crlf.md"),
        vec!["0 section <-> Café ☕", "1 prose <0> Line one\nline two"]
    );
    assert_eq!(show(&p, &doc(&p, "crlf.md").title), "Café ☕");
    // a lone CR is a line break too
    assert_eq!(
        outline(&p, "cr.md"),
        vec!["0 section <-> Old Mac", "1 prose <0> line one\nline two"]
    );
    // the title falls back to the file name
    assert_eq!(show(&p, &doc(&p, "guide/deep/x.md").title), "x");
    let uber = doc(&p, "guide/Über Uns.md");
    assert_eq!(show(&p, &uber.title), "Über Uns");
    assert_eq!(uber.name, "ber-uns");
    // names are unique under one parent, ignoring case, in path order
    assert_eq!(doc(&p, "guide/notes.markdown").name, "notes");
    assert_eq!(doc(&p, "guide/notes.md").name, "notes-2");
    // folders become folders, the empty one too
    let folders: Vec<(&str, Option<usize>, &str)> = p
        .folders
        .iter()
        .map(|f| (f.path.as_str(), f.parent, f.name.as_str()))
        .collect();
    assert_eq!(
        folders,
        vec![
            ("empty", None, "empty"),
            ("guide", None, "guide"),
            ("guide/deep", Some(1), "deep")
        ]
    );
    assert_eq!(setup_doc.parent, Some(1));
    assert_eq!(doc(&p, "crlf.md").parent, None);
    assert_eq!(doc(&p, "guide/deep/x.md").parent, Some(2));
    // only mapped types, and nothing to report
    for d in &p.docs {
        for b in &d.blocks {
            assert!(
                ["section", "prose", "code", "table"].contains(&b.content.block_type()),
                "{}",
                b.content.block_type()
            );
        }
    }
    assert!(p.unmapped.is_empty(), "{:?}", p.unmapped);
    // 3 folders, 7 docs, and their blocks
    let content: usize = p.docs.iter().map(|d| d.blocks.len()).sum();
    assert_eq!(p.block_count(), 3 + 7 + content);
    // bytes that are not UTF-8 refuse as the export import's unreadable file does
    let e = mi::convert(
        &pack(),
        &[],
        &[MarkdownFile {
            path: "bad.md".into(),
            bytes: vec![b'#', b' ', 0xff, 0xfe],
        }],
    )
    .unwrap_err();
    assert_eq!(e.code, "E_FILE_FORMAT");
    assert_eq!(
        e.message,
        "bad.md:1:1: cannot read the file: stream did not contain valid UTF-8"
    );
    assert_eq!(e.fix, "check the file");
}

#[test]
fn m4bc2_front_matter_problems_stay_as_text_with_a_row() {
    let files = [
        md(
            "good.md",
            "---\ntitle: Real Title\ndoc_type: page\n---\n# Heading\n\nText.\n",
        ),
        md("close.md", "---\ntitel: Oops\n---\n# From Heading\n"),
        md("dup.md", "---\ntitle: A\ntitle: B\n---\nBody only.\n"),
        md("badyaml.md", "---\ntitle: [unclosed\n---\n## Sub\n"),
        md("badvalue.md", "---\ntitle: 42\ndoc_type: page\n---\ntext\n"),
        md("seq.md", "---\n- a\n---\n"),
        md("crlf.md", "---\r\ntitle: Win\r\n---\r\nBody\r\n"),
        md("emptyfm.md", "---\n---\nBody\n"),
        md("open.md", "---\ntitle: x\n"),
        md("brace.md", "---\ntitle: Use {{x}}\n---\n"),
    ];
    let p = convert(&files);
    let good = doc(&p, "good.md");
    assert_eq!(show(&p, &good.title), "Real Title");
    assert_eq!(good.doc_type, "page");
    assert_eq!(
        outline(&p, "good.md"),
        vec!["0 section <-> Heading", "1 prose <0> Text."]
    );
    // a close key is no key: the front matter stays as text, the title comes from the heading
    let close = doc(&p, "close.md");
    assert_eq!(show(&p, &close.title), "From Heading");
    assert_eq!(close.doc_type, "overview");
    assert_eq!(
        outline(&p, "close.md"),
        vec![
            "0 code <-> [yaml] ---\ntitel: Oops\n---",
            "1 section <-> From Heading"
        ]
    );
    // no heading: the title is the file name
    assert_eq!(show(&p, &doc(&p, "dup.md").title), "dup");
    assert_eq!(
        outline(&p, "dup.md"),
        vec![
            "0 code <-> [yaml] ---\ntitle: A\ntitle: B\n---",
            "1 prose <-> Body only."
        ]
    );
    assert_eq!(show(&p, &doc(&p, "badyaml.md").title), "Sub");
    // a bad value voids the whole front matter, its valid doc_type too
    let badvalue = doc(&p, "badvalue.md");
    assert_eq!(show(&p, &badvalue.title), "badvalue");
    assert_eq!(badvalue.doc_type, "overview");
    assert_eq!(
        outline(&p, "seq.md"),
        vec!["0 code <-> [yaml] ---\n- a\n---"]
    );
    assert_eq!(show(&p, &doc(&p, "crlf.md").title), "Win");
    assert_eq!(outline(&p, "crlf.md"), vec!["0 prose <-> Body"]);
    assert_eq!(show(&p, &doc(&p, "emptyfm.md").title), "emptyfm");
    assert_eq!(outline(&p, "emptyfm.md"), vec!["0 prose <-> Body"]);
    // no closing line: no front matter, only Markdown
    assert_eq!(show(&p, &doc(&p, "open.md").title), "open");
    assert_eq!(
        outline(&p, "open.md"),
        vec!["0 prose <-> ---", "1 prose <-> title: x"]
    );
    // a title is text: its braces bind to nothing
    assert_eq!(show(&p, &doc(&p, "brace.md").title), "Use \\{{x}}");
    assert_eq!(
        rows(&p),
        vec![
            row("badvalue.md", 2, "front_matter"),
            row("badyaml.md", 3, "front_matter"),
            row("close.md", 2, "front_matter"),
            row("dup.md", 2, "front_matter"),
            row("seq.md", 1, "front_matter"),
        ]
    );
    assert!(
        p.unmapped
            .iter()
            .all(|u| u.kind == UnmappedKind::FrontMatter)
    );
}

/// External links in every CommonMark form rdy's renderer can show as a link.
const EXTERNAL_LINKS: &str = "# Ext\n\
    \n\
    [site][r] and [again][] and [r] and [top][]\n\
    \n\
    [titled](https://example.com/t \"Site title\") and <https://auto.example/a_b*c>\n\
    \n\
    <a@b.c> and [angle](<https://example.com/a>) and [paren](https://example.com/p_(x))\n\
    \n\
    [*two*\n\
    lines](https://example.com/2) [](https://example.com/empty) [ftp](ftp://example.com/f)\n\
    \n\
    [r]: https://example.com\n\
    [again]: https://example.com/again 'T'\n\
    [top]: #ext\n";

const EXTERNAL_LINKS_OUTLINE: [&str; 5] = [
    "0 section <-> Ext",
    // a definition every use of which became a link is dropped; a collapsed reference
    // (`[top][]`) is replaced with its `[]`
    "1 prose <0> [site](https://example.com) and [again](https://example.com/again) and [r](https://example.com) and {{ext.md@0|top}}",
    // a title is dropped (rdy links have none); an autolink's text is literal
    "2 prose <0> [titled](https://example.com/t) and [https://auto.example/a_b\\*c](https://auto.example/a_b*c)",
    // an email autolink is a mailto link; parentheses in a target are escaped
    "3 prose <0> [a@b.c](mailto:a@b.c) and [angle](https://example.com/a) and [paren](https://example.com/p_\\(x\\))",
    // link text on one line; an empty text shows the URL; a scheme rdy never links keeps its
    // source text
    "4 prose <0> [*two* lines](https://example.com/2) [https://example.com/empty](https://example.com/empty) [ftp](ftp://example.com/f)",
];

#[test]
fn m4bc2_links_resolve_across_files_and_duplicate_headings() {
    let index = "# Home\n\
        \n\
        [setup](guide/setup.md)\n\
        \n\
        [install](guide/setup.md#install) and [again](guide/setup.md#install-1)\n\
        \n\
        [café](guide/setup.md#caf%C3%A9) and [notes](guide/my%20notes.md)\n\
        \n\
        [here](#local-heading) and [top](#home) and [self](index.md)\n\
        \n\
        [ext](https://example.com/x.md) <https://auto.example> [mail](mailto:a@b.c) [proto](//cdn.example/x.md)\n\
        \n\
        [missing](nope.md) [excluded](drafts/hidden.md)\n\
        \n\
        [escape](../outside.md) [pdf](spec.pdf)\n\
        \n\
        [badfrag](guide/setup.md#nope) [enc](guide%2Fsetup.md)\n\
        \n\
        [drive](C:/x.md) [nul](a%00.md) [dir](guide/) [query](guide/setup.md?x=1)\n\
        \n\
        [root dir](/a/b/) [root index](/c/d) [root frag](/a/b.md#heading)\n\
        \n\
        [root missing](/missing/) [root two](/x/y) [root](/)\n\
        \n\
        ## Local Heading\n\
        \n\
        [ref style][r] and [@at](guide/setup.md)\n\
        \n\
        [r]: guide/setup.md#install\n\
        [unused]: https://example.com\n";
    let setup = "# Setup\n\
        \n\
        ## Install\n\
        \n\
        ## Install\n\
        \n\
        ## Café\n\
        \n\
        [back](../index.md) [up](../../index.md)\n";
    let files = [
        md("index.md", index),
        md("guide/setup.md", setup),
        md("guide/my notes.md", "Notes\n"),
        md("a/b.md", "# Heading\n"),
        md("c/d/index.md", "D\n"),
        md("x/y.md", "Y\n"),
        md("x/y/index.md", "YI\n"),
        md("ext.md", EXTERNAL_LINKS),
    ];
    let p = convert(&files);
    assert_eq!(
        outline(&p, "index.md"),
        vec![
            "0 section <-> Home",
            "1 prose <0> {{guide/setup.md|setup}}",
            // duplicate headings get numeric suffixes in their doc
            "2 prose <0> {{guide/setup.md@1|install}} and {{guide/setup.md@2|again}}",
            // a percent-encoded fragment and path decode once
            "3 prose <0> {{guide/setup.md@3|café}} and {{guide/my notes.md|notes}}",
            "4 prose <0> {{index.md@12|here}} and {{index.md@0|top}} and {{index.md|self}}",
            // external links stay links, in the inline form rdy reads; an autolink shows its
            // URL; a protocol-relative target, which rdy never links, keeps its source text
            "5 prose <0> [ext](https://example.com/x.md) [https://auto.example](https://auto.example) [mail](mailto:a@b.c) [proto](//cdn.example/x.md)",
            // missing, excluded, escaping, non-Markdown, unknown fragment, encoded separator,
            // drive, NUL, directory and query targets stay as their source text
            "6 prose <0> [missing](nope.md) [excluded](drafts/hidden.md)",
            "7 prose <0> [escape](../outside.md) [pdf](spec.pdf)",
            "8 prose <0> [badfrag](guide/setup.md#nope) [enc](guide%2Fsetup.md)",
            "9 prose <0> [drive](C:/x.md) [nul](a%00.md) [dir](guide/) [query](guide/setup.md?x=1)",
            // root links resolve from the source root (D-H5MKZ)
            "10 prose <0> {{a/b.md|root dir}} {{c/d/index.md|root index}} {{a/b.md@0|root frag}}",
            // no match, or two matches (x/y.md and x/y/index.md), stay as text; `/` is index.md
            "11 prose <0> [root missing](/missing/) [root two](/x/y) {{index.md|root}}",
            "12 section <0> Local Heading",
            // a reference link resolves through its definition; a leading @ is escaped
            "13 prose <12> {{guide/setup.md@1|ref style}} and {{guide/setup.md|\\@at}}",
            // a definition every use of which became a ref is dropped; an unused one stays
            "14 prose <12> [unused]: https://example.com",
        ]
    );
    assert_eq!(
        outline(&p, "guide/setup.md"),
        vec![
            "0 section <-> Setup",
            "1 section <0> Install",
            "2 section <0> Install",
            "3 section <0> Café",
            // `..` resolves inside the root only
            "4 prose <3> {{index.md|back}} [up](../../index.md)",
        ]
    );
    // every external link rdy can show becomes the inline form its renderer reads: reference
    // links, titled links, autolinks and email autolinks too (rdy-render's
    // m4bc2_imported_external_links_render_as_anchors renders these blocks)
    assert_eq!(outline(&p, "ext.md"), EXTERNAL_LINKS_OUTLINE);
    assert_eq!(
        rows(&p),
        vec![
            row("guide/setup.md", 9, "link"),
            row("index.md", 13, "link"),
            row("index.md", 15, "link"),
            row("index.md", 17, "link"),
            row("index.md", 19, "link"),
            row("index.md", 23, "link"),
        ]
    );
}

#[test]
fn m4bc2_unsupported_spans_and_literal_refs_keep_their_text() {
    let u = "# Title {{x}}\n\
        \n\
        Text with <span>html</span> inline.\n\
        \n\
        ![diagram](img/d.png)\n\
        \n\
        <div>\nblock html\n</div>\n\
        \n\
        ~~struck~~ text\n\
        \n\
        - [x] done\n\
        \n\
        Footnote ref[^n].\n\
        \n\
        [^n]: The note.\n\
        \n\
        > [!WARNING]\n> careful\n\
        \n\
        Literal {{D-12345}} and {{alias:D-12345}} and {{KEY|words}} and \\{{kept}} and `{{code}}`.\n\
        \n\
        | a | b |\n|---|---|\n| {{c}} | 2 | extra |\n\
        \n\
        ```\n{{raw}}\n```\n";
    let p = convert(&[md("u.md", u)]);
    assert_eq!(
        outline(&p, "u.md"),
        vec![
            "0 section <-> Title \\{{x}}",
            "1 prose <0> Text with <span>html</span> inline.",
            "2 prose <0> ![diagram](img/d.png)",
            "3 prose <0> <div>\nblock html\n</div>",
            "4 prose <0> ~~struck~~ text",
            "5 prose <0> - [x] done",
            "6 prose <0> Footnote ref[^n].",
            "7 prose <0> [^n]: The note.",
            "8 prose <0> > [!WARNING]\n> careful",
            // source braces never bind: not an id, a cited `alias:id` nor a key
            "9 prose <0> Literal \\{{D-12345}} and \\{{alias:D-12345}} and \\{{KEY|words}} and \\{{kept}} and `\\{{code}}`.",
            // a row with more cells than its header would lose one: the table stays as text
            "10 prose <0> | a | b |\n|---|---|\n| \\{{c}} | 2 | extra |",
            // code reads no references, so it keeps its braces as they are
            "11 code <0> [] {{raw}}",
        ]
    );
    assert_eq!(
        rows(&p),
        vec![
            row("u.md", 3, "html"),
            row("u.md", 5, "image"),
            row("u.md", 7, "html"),
            row("u.md", 11, "extension"),
            row("u.md", 13, "extension"),
            row("u.md", 15, "extension"),
            row("u.md", 17, "extension"),
            row("u.md", 19, "extension"),
            row("u.md", 26, "extension"),
        ]
    );
    // no prose body or title holds a reference rdy would read
    for b in &doc(&p, "u.md").blocks {
        let text = match &b.content {
            PreparedContent::Section { title } => show(&p, title),
            PreparedContent::Prose { body } => show(&p, body),
            _ => continue,
        };
        assert!(ref_spans(&text, RefMode::Strict).is_empty(), "{text}");
    }
    assert_eq!(UnmappedKind::NonMarkdownFile.as_str(), "non_markdown_file");
    assert_eq!(
        serde_json::to_value(&p.unmapped[0]).unwrap(),
        serde_json::json!({"path": "u.md", "line": 3, "kind": "html"})
    );
}

#[test]
fn m4bc2_parser_bounds_refuse_before_unbounded_growth() {
    let one = |path: &str, text: String| mi::convert(&pack(), &[], &[md(path, &text)]);
    // parser nesting: n block quotes hold one paragraph at depth n + 1
    assert!(one("q.md", format!("{} x\n", ">".repeat(127))).is_ok());
    assert_limit(
        one("q.md", format!("{} x\n", ">".repeat(128))),
        "Parser nesting",
        128,
    );
    // hostile depth refuses without exhausting the stack
    assert_limit(
        one("q.md", format!("{} x\n", ">".repeat(100_000))),
        "Parser nesting",
        128,
    );
    let lists: String = (0..500)
        .map(|i| format!("{}- x\n", "  ".repeat(i)))
        .collect();
    assert_limit(one("l.md", lists), "Parser nesting", 128);
    assert_limit(
        one("m.md", format!("{}x\n", "- ".repeat(50_000))),
        "Parser nesting",
        128,
    );
    let stars = "*".repeat(20_000);
    assert_limit(
        one("e.md", format!("{stars}x{stars}\n")),
        "Parser nesting",
        128,
    );
    let brackets = format!("{}x{}\n", "[".repeat(50_000), "](a.md)".repeat(50_000));
    assert!(one("b.md", brackets).is_ok());
    // generated blocks: the doc and its paragraphs
    assert!(one("p.md", "a\n\n".repeat(99_999)).is_ok());
    assert_limit(
        one("p.md", "a\n\n".repeat(100_000)),
        "Generated blocks",
        100_000,
    );
    // headings are counted before any block is built
    assert_limit(
        one("h.md", "# h\n\n".repeat(100_000)),
        "Generated blocks",
        100_000,
    );
    // unmapped rows
    let p = one("i.md", "![](x.png)\n\n".repeat(10_000)).unwrap();
    assert_eq!(p.unmapped.len(), 10_000);
    assert_limit(
        one("i.md", "![](x.png)\n\n".repeat(10_001)),
        "Unmapped rows",
        10_000,
    );
    // front matter per file: the bytes between the two fence lines
    let fm = |n: usize| format!("---\ntitle: {}\n---\n", "x".repeat(n - 8));
    let p = one("f.md", fm(65_536)).unwrap();
    assert_eq!(show(&p, &p.docs[0].title).len(), 65_528);
    assert_limit(one("f.md", fm(65_537)), "Front matter per file", 65_536);
    // relative path bytes
    let long = format!("{}.md", "a".repeat(4_093));
    assert!(one(&long, "x\n".into()).is_ok());
    let longer = format!("{}.md", "a".repeat(4_094));
    assert_limit(one(&longer, "x\n".into()), "Relative path bytes", 4_096);
    // folder depth, from a file's path or a directory's
    let deep = |n: usize| format!("{}x.md", "d/".repeat(n));
    assert!(one(&deep(32), "x\n".into()).is_ok());
    assert_limit(one(&deep(33), "x\n".into()), "Folder depth", 32);
    let dir = vec!["d/".repeat(33).trim_end_matches('/').to_string()];
    assert_limit(mi::convert(&pack(), &dir, &[]), "Folder depth", 32);
    // a path that is not a plain relative path refuses as an unsafe source path
    for bad in [
        "/abs.md",
        "a/../b.md",
        "a//b.md",
        "./a.md",
        "a\\b.md",
        "C:/a.md",
        "",
    ] {
        let e = one(bad, "x\n".into()).unwrap_err();
        assert_eq!(e.code, "E_BAD_INPUT", "{bad}");
        assert_eq!(
            e.message,
            format!("Markdown source path is not a contained regular file or directory: {bad}")
        );
        assert_eq!(e.fix, "copy regular files into a private source directory");
    }
}

#[test]
fn m4bc2_unknown_doc_type_refuses_before_any_append() {
    let pack = pack();
    let known = pack
        .doc_types
        .keys()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    for text in [
        "---\ntitle: A\ndoc_type: decsion\n---\nBody\n",
        // other front-matter problems do not hide an unknown type
        "---\ntags: x\ndoc_type: decsion\n---\nBody\n",
    ] {
        let files = [md("notes/a.md", text), md("notes/b.md", "fine\n")];
        let e = mi::convert(&pack, &[], &files).unwrap_err();
        assert_eq!(e.code, "E_DOC_TYPE");
        assert_eq!(e.message, "notes/a.md:3:1: unknown doc_type \"decsion\"");
        assert_eq!(e.fix, format!("use one of: {known}"));
    }
    // a known type is taken as written
    let p = mi::convert(&pack, &[], &[md("a.md", "---\ndoc_type: flows\n---\n")]).unwrap();
    assert_eq!(p.docs[0].doc_type, "flows");
}

/// `rdy_write`'s `markdown` op: the sent text read back into a doc tree (D-1JVRB).
mod mdw2 {
    use super::pack;
    use rdy_engine::markdown_write::{self as mw, Changes, DocTree, NodeBlock};
    use rdy_engine::{Materialized, Rdy, RdyError, Scope, Session, WriteRequest, parse_ops};
    use rdy_model::{Block, BlockId, FieldValue, Op, Role};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    const DOC: &str = "d-00000";
    const ONE_PAGE: &str = "read the whole doc in one page: call rdy_read with a larger max_tokens (the limit is 100000), then edit that text";

    fn bid(id: &str) -> BlockId {
        BlockId::parse(id).unwrap_or_else(|e| panic!("{id}: {e}"))
    }

    fn s(v: &str) -> FieldValue {
        FieldValue::Str(v.to_string())
    }

    fn list(items: &[&str]) -> FieldValue {
        FieldValue::List(items.iter().map(|i| s(i)).collect())
    }

    fn block(
        id: &str,
        block_type: &str,
        parent: &str,
        order: &str,
        fields: &[(&str, FieldValue)],
        body: &str,
    ) -> Block {
        Block {
            id: bid(id),
            block_type: block_type.to_string(),
            parent: (!parent.is_empty()).then(|| bid(parent)),
            order: order.to_string(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            body: body.to_string(),
            links: BTreeMap::new(),
            pins: BTreeMap::new(),
            foreign: Default::default(),
            read_identity: None,
        }
    }

    /// The doc `Guide` and `blocks`.
    fn stored(blocks: Vec<Block>) -> Materialized {
        let doc = block(DOC, "doc", "", "a", &[("title", s("Guide"))], "");
        let ops: Vec<Op> = std::iter::once(doc)
            .chain(blocks)
            .map(|block| Op::Create { block })
            .collect();
        Materialized::default().with(&ops)
    }

    fn render(m: &Materialized) -> String {
        mw::render_doc(&pack(), m, &bid(DOC), &BTreeMap::new())
    }

    fn parse(m: &Materialized, text: &str) -> Result<DocTree, RdyError> {
        mw::read_doc(&pack(), m, &bid(DOC), &BTreeMap::new(), text)
    }

    fn tree(m: &Materialized, text: &str) -> DocTree {
        parse(m, text).unwrap_or_else(|e| panic!("{e:?}\n{text}"))
    }

    /// `text` with its one `from` as `to`.
    fn edit(text: &str, from: &str, to: &str) -> String {
        assert_eq!(text.matches(from).count(), 1, "{from:?} in\n{text}");
        text.replacen(from, to, 1)
    }

    /// `body` lines between the title line and the doc end mark of `text`.
    fn framed(text: &str, body: &str) -> String {
        let title = text.lines().next().unwrap();
        let mark = text.lines().last().unwrap();
        format!("{title}\n\n{body}\n\n{mark}")
    }

    /// The anchored blocks the text changes.
    fn changed(t: &DocTree) -> Vec<(String, Changes)> {
        t.nodes
            .iter()
            .filter_map(|n| match &n.block {
                NodeBlock::Anchored { id, changes } if !changes.is_empty() => {
                    Some((id.to_string(), changes.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn anchored(t: &DocTree) -> Vec<String> {
        t.nodes
            .iter()
            .filter_map(|n| match &n.block {
                NodeBlock::Anchored { id, .. } => Some(id.to_string()),
                _ => None,
            })
            .collect()
    }

    /// The label of node `i`: its id, or `+<index>` for a new block.
    fn label(t: &DocTree, i: usize) -> String {
        match &t.nodes[i].block {
            NodeBlock::Anchored { id, .. } => id.to_string(),
            NodeBlock::New { .. } => format!("+{i}"),
        }
    }

    fn parent_of(t: &DocTree, node: &str) -> String {
        let i = (0..t.nodes.len())
            .find(|&i| label(t, i) == node)
            .unwrap_or_else(|| panic!("no node {node}"));
        t.nodes[i].parent.map_or("-".into(), |p| label(t, p))
    }

    /// Each new block as `parent type body-or-fields`.
    fn new_blocks(t: &DocTree) -> Vec<String> {
        (0..t.nodes.len())
            .filter_map(|i| match &t.nodes[i].block {
                NodeBlock::New {
                    block_type,
                    fields,
                    body,
                } => {
                    let parent = t.nodes[i].parent.map_or("-".into(), |p| label(t, p));
                    let fields: Vec<String> = fields
                        .iter()
                        .map(|(k, v)| format!("{k}={}", rdy_engine::field_json(v)))
                        .collect();
                    Some(format!(
                        "{parent} {block_type} [{}] {body}",
                        fields.join(" ")
                    ))
                }
                _ => None,
            })
            .collect()
    }

    fn set(fields: &[(&str, FieldValue)]) -> Changes {
        Changes {
            set: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            ..Changes::default()
        }
    }

    fn body(b: &str) -> Changes {
        Changes {
            body: Some(b.to_string()),
            ..Changes::default()
        }
    }

    /// The unedited read gives back every stored block, unchanged, under its stored parent.
    fn unchanged(m: &Materialized) -> String {
        let text = render(m);
        let t = tree(m, &text);
        assert_eq!(t.title, None, "{text}");
        assert_eq!(changed(&t), vec![], "{text}");
        assert_eq!(new_blocks(&t), Vec::<String>::new(), "{text}");
        assert_eq!(anchored(&t).len(), m.len() - 1, "{text}");
        for id in anchored(&t) {
            let parent = m.get(&bid(&id)).unwrap().parent.as_ref().unwrap();
            let kind = &m.get(parent).unwrap().block_type;
            if kind == "doc" {
                assert_eq!(parent_of(&t, &id), "-", "{id}\n{text}");
            } else if kind == "section" {
                assert_eq!(parent_of(&t, &id), parent.to_string(), "{id}\n{text}");
            }
        }
        text
    }

    /// A doc with the section `Rules` holding `b` and then a claim.
    fn around(
        id: &str,
        block_type: &str,
        fields: &[(&str, FieldValue)],
        body: &str,
    ) -> Materialized {
        stored(vec![
            block("s-00001", "section", DOC, "a", &[("title", s("Rules"))], ""),
            block(id, block_type, "s-00001", "a", fields, body),
            block("c-0000Z", "claim", "s-00001", "b", &[], "It holds."),
        ])
    }

    /// The block reads back unchanged, and `from` edited to `to` gives only `want`.
    fn reads_back(
        (id, block_type): (&str, &str),
        fields: &[(&str, FieldValue)],
        stored_body: &str,
        (from, to): (&str, &str),
        want: Changes,
    ) {
        let m = around(id, block_type, fields, stored_body);
        let text = unchanged(&m);
        let t = tree(&m, &edit(&text, from, to));
        assert_eq!(changed(&t), vec![(id.to_string(), want)], "{text}");
        assert_eq!(new_blocks(&t), Vec::<String>::new(), "{text}");
    }

    macro_rules! plain_reads_back {
        ($name:ident, $id:literal, $kind:literal) => {
            #[test]
            fn $name() {
                reads_back(
                    ($id, $kind),
                    &[],
                    "Old words.",
                    ("Old words.", "New words."),
                    body("New words."),
                );
                reads_back(
                    ($id, $kind),
                    &[],
                    "One.\n\nTwo.",
                    ("Two.", "Three."),
                    body("One.\n\nThree."),
                );
            }
        };
    }

    plain_reads_back!(mdw2_prose_reads_back, "p-00001", "prose");
    plain_reads_back!(mdw2_claim_reads_back, "c-00001", "claim");
    plain_reads_back!(mdw2_requirement_reads_back, "r-00001", "requirement");
    plain_reads_back!(mdw2_constraint_reads_back, "k-00001", "constraint");
    plain_reads_back!(mdw2_value_reads_back, "v-00001", "value");
    plain_reads_back!(mdw2_entity_reads_back, "en-00001", "entity");
    plain_reads_back!(mdw2_example_reads_back, "e-00001", "example");
    plain_reads_back!(mdw2_note_reads_back, "n-00001", "note");

    macro_rules! named_reads_back {
        ($name:ident, $id:literal, $kind:literal) => {
            #[test]
            fn $name() {
                let fields = [("name", s("Ledger")), ("aliases", list(&["book"]))];
                reads_back(
                    ($id, $kind),
                    &fields,
                    "The record — kept.",
                    ("**Ledger**", "**Journal**"),
                    set(&[("name", s("Journal"))]),
                );
                reads_back(
                    ($id, $kind),
                    &fields,
                    "- one\n- two",
                    ("- two", "- three"),
                    body("- one\n- three"),
                );
                unchanged(&around($id, $kind, &fields, "First.\n\nSecond."));
            }
        };
    }

    named_reads_back!(mdw2_term_reads_back, "t-00001", "term");
    named_reads_back!(mdw2_component_reads_back, "m-00001", "component");
    named_reads_back!(mdw2_actor_reads_back, "a-00001", "actor");
    named_reads_back!(mdw2_interface_reads_back, "i-00001", "interface");

    #[test]
    fn mdw2_doc_reads_back() {
        let m = stored(vec![block("p-00001", "prose", DOC, "a", &[], "Text.")]);
        let text = unchanged(&m);
        let t = tree(&m, &edit(&text, "# Guide", "# Handbook"));
        assert_eq!(t.title.as_deref(), Some("Handbook"));
        assert_eq!(changed(&t), vec![]);
        assert_eq!(t.digest.len(), 12);
        assert!(text.ends_with(&format!("`/{DOC}@{}`", t.digest)), "{text}");
        assert_eq!(mw::sent_digest(&bid(DOC), &text).unwrap(), t.digest);
        // an empty doc
        unchanged(&stored(vec![]));
    }

    #[test]
    fn mdw2_section_reads_back() {
        let m = stored(vec![
            block(
                "s-00001",
                "section",
                DOC,
                "a",
                &[("title", s("A `x` b"))],
                "",
            ),
            block("p-00001", "prose", "s-00001", "a", &[], "In A."),
            block(
                "s-00002",
                "section",
                "s-00001",
                "b",
                &[("title", s("Inner"))],
                "",
            ),
            block("p-00002", "prose", "s-00002", "a", &[], "Deep."),
            block("p-00003", "prose", "s-00001", "c", &[], "In A again."),
            block("s-00003", "section", DOC, "b", &[("title", s("B"))], ""),
            block("s-00004", "section", DOC, "c", &[("title", s("C"))], ""),
            block("p-00004", "prose", DOC, "d", &[], "In the doc."),
        ]);
        let text = unchanged(&m);
        let t = tree(&m, &edit(&text, "## B", "## Better"));
        assert_eq!(
            changed(&t),
            vec![("s-00003".to_string(), set(&[("title", s("Better"))]))]
        );
        // a title reads back as written, escapes and marks included
        for title in ["\\*x\\*", "&amp; <b>", "C #", "# one", "", "a {#b}"] {
            unchanged(&stored(vec![block(
                "s-00001",
                "section",
                DOC,
                "a",
                &[("title", s(title))],
                "",
            )]));
        }
        // the heading level places the section
        let t = tree(&m, &edit(&text, "## B {", "### B {"));
        assert_eq!(parent_of(&t, "s-00003"), "s-00001");
        let t = tree(&m, &edit(&text, "## C {", "### C {"));
        assert_eq!(parent_of(&t, "s-00004"), "s-00003");
    }

    #[test]
    fn mdw2_flow_reads_back() {
        let fields = [
            ("name", s("Ship")),
            ("steps", list(&["Build", "Test\nit all", "Send"])),
        ];
        reads_back(
            ("f-00001", "flow"),
            &fields,
            "",
            ("3. Send", "3. Post"),
            set(&[("steps", list(&["Build", "Test\nit all", "Post"]))]),
        );
        reads_back(
            ("f-00001", "flow"),
            &fields,
            "Why.\n\nAnd how.",
            ("**Flow: Ship**", "**Flow: Release**"),
            set(&[("name", s("Release"))]),
        );
        reads_back(
            ("f-00001", "flow"),
            &fields,
            "Why.",
            ("2. Test\nit all\n3. Send", "2. Send"),
            set(&[("steps", list(&["Build", "Send"]))]),
        );
        // a body that is a numbered list of its own stays the body
        unchanged(&around("f-00001", "flow", &fields, "1. first\n2. then"));
        // a step added without a new number, and a loose list
        let m = around("f-00001", "flow", &fields, "Why.");
        let t = tree(
            &m,
            &edit(&render(&m), "1. Build\n", "1. Build\n\n1. Check\n\n"),
        );
        assert_eq!(
            changed(&t)[0].1,
            set(&[("steps", list(&["Build", "Check", "Test\nit all", "Send"]))])
        );
    }

    #[test]
    fn mdw2_figure_reads_back() {
        let fields = [
            ("alt", s("a [b] \\ c\nd")),
            ("blob", s("abc123")),
            ("media_type", s("image/png")),
            ("dark_blob", s("def456")),
        ];
        reads_back(
            ("fg-00001", "figure"),
            &fields,
            "",
            ("a \\[b\\]", "an \\[e\\]"),
            set(&[("alt", s("an [e] \\ c d"))]),
        );
        reads_back(
            ("fg-00001", "figure"),
            &fields,
            "",
            ("image/png", "image/webp"),
            set(&[("media_type", s("image/webp"))]),
        );
    }

    #[test]
    fn mdw2_diagram_reads_back() {
        let lang = ("lang", s("mermaid"));
        let fields = [lang.clone(), ("alt", s("The flow"))];
        let source = "graph TD\n  A{{Go?}} --> B\n\n`/p-00009`\n";
        reads_back(
            ("dg-00001", "diagram"),
            &fields,
            source,
            ("--> B", "--> C"),
            body("graph TD\n  A{{Go?}} --> C\n\n`/p-00009`\n"),
        );
        reads_back(
            ("dg-00001", "diagram"),
            &fields,
            source,
            ("The flow", "A flow"),
            set(&[("alt", s("A flow"))]),
        );
        // without alt text the block has no end mark
        reads_back(
            ("dg-00001", "diagram"),
            std::slice::from_ref(&lang),
            "a-->b",
            ("a-->b", "a-->c"),
            body("a-->c"),
        );
        reads_back(
            ("dg-00001", "diagram"),
            std::slice::from_ref(&lang),
            "a-->b",
            ("`dg-00001` ", "`dg-00001` Now named"),
            set(&[("alt", s("Now named"))]),
        );
        let m = around("dg-00001", "diagram", &fields, "a-->b");
        let t = tree(&m, &edit(&render(&m), "`dg-00001` The flow", "`dg-00001` "));
        let unset = Changes {
            unset: vec!["alt".to_string()],
            ..Changes::default()
        };
        assert_eq!(changed(&t), vec![("dg-00001".to_string(), unset)]);
    }

    #[test]
    fn mdw2_code_reads_back() {
        let fields = [("lang", s("rust"))];
        let source = "fn a() {}\n\n```\n`/p-00009`\n`p-00009` x\n```\n";
        reads_back(
            ("cd-00001", "code"),
            &fields,
            source,
            ("fn a() {}", "fn b() {}"),
            body("fn b() {}\n\n```\n`/p-00009`\n`p-00009` x\n```\n"),
        );
        reads_back(
            ("cd-00001", "code"),
            &fields,
            "x",
            ("```rust", "```toml"),
            set(&[("lang", s("toml"))]),
        );
        let m = around("cd-00001", "code", &fields, "x");
        let t = tree(&m, &edit(&render(&m), "```rust", "```"));
        assert_eq!(changed(&t)[0].1.unset, ["lang"]);
    }

    #[test]
    fn mdw2_table_reads_back() {
        let row = |cells: Vec<FieldValue>| FieldValue::List(cells);
        let fields = [
            ("columns", list(&["Name", "Count|n"])),
            (
                "rows",
                row(vec![
                    row(vec![s("a\nb"), FieldValue::Int(5)]),
                    row(vec![s("c|d \\"), FieldValue::Int(6)]),
                    row(vec![s("{{p-00009}}"), FieldValue::Bool(true)]),
                ]),
            ),
        ];
        reads_back(
            ("tb-00001", "table"),
            &fields,
            "",
            ("| a b | 5 |", "| a b | 7 |"),
            set(&[(
                "rows",
                row(vec![
                    row(vec![s("a\nb"), s("7")]),
                    row(vec![s("c|d \\"), FieldValue::Int(6)]),
                    row(vec![s("{{p-00009}}"), FieldValue::Bool(true)]),
                ]),
            )]),
        );
        // a new row leaves the stored values of the rows around it; `\|` reads as `|`
        reads_back(
            ("tb-00001", "table"),
            &fields,
            "",
            ("| a b | 5 |\n", "| a b | 5 |\n| e \\| f | 8 |\n"),
            set(&[(
                "rows",
                row(vec![
                    row(vec![s("a\nb"), FieldValue::Int(5)]),
                    row(vec![s("e | f"), s("8")]),
                    row(vec![s("c|d \\"), FieldValue::Int(6)]),
                    row(vec![s("{{p-00009}}"), FieldValue::Bool(true)]),
                ]),
            )]),
        );
        reads_back(
            ("tb-00001", "table"),
            &fields,
            "",
            ("| Name |", "| Label |"),
            set(&[("columns", list(&["Label", "Count|n"]))]),
        );
        let none = FieldValue::List(vec![]);
        unchanged(&around(
            "tb-00001",
            "table",
            &[("columns", none.clone()), ("rows", none)],
            "",
        ));
    }

    /// A supporting block reads back, and any change of its text refuses and names it.
    fn supporting_reads_back(
        (id, block_type): (&str, &str),
        fields: &[(&str, FieldValue)],
        stored_body: &str,
        (from, to): (&str, &str),
    ) {
        let m = around(id, block_type, fields, stored_body);
        let text = unchanged(&m);
        let e = parse(&m, &edit(&text, from, to)).unwrap_err();
        assert_eq!(e.code, "E_BAD_INPUT", "{e:?}");
        assert_eq!(
            e.message,
            format!("{id} ({block_type}) is a supporting block, and its text changed")
        );
        assert_eq!(
            e.fix,
            "keep its text as read; change it with an update op; if the block changed after your read, read the doc again"
        );
    }

    #[test]
    fn mdw2_decision_reads_back() {
        let fields = [
            ("statement", s("We ship.")),
            ("status", s("proposed")),
            ("options", list(&["now", "later"])),
        ];
        supporting_reads_back(
            ("D-00001", "decision"),
            &fields,
            "Why.\n\nMore.",
            ("later", "never"),
        );
        supporting_reads_back(
            ("D-00001", "decision"),
            &fields,
            "",
            ("We ship.", "We wait."),
        );
    }

    #[test]
    fn mdw2_question_reads_back() {
        let fields = [("prompt", s("Ship now?"))];
        supporting_reads_back(("Q-00001", "question"), &fields, "", ("Ship now?", "Ship?"));
        supporting_reads_back(
            ("Q-00001", "question"),
            &fields,
            "Context.",
            ("Context.", "Other."),
        );
    }

    #[test]
    fn mdw2_rationale_reads_back() {
        supporting_reads_back(
            ("ra-00001", "rationale"),
            &[],
            "Because.",
            ("Because.", "So."),
        );
    }

    #[test]
    fn mdw2_finding_reads_back() {
        supporting_reads_back(
            ("F-00001", "finding"),
            &[],
            "Seen.\n\nTwice.",
            ("Twice.", "Once."),
        );
    }

    #[test]
    fn mdw2_source_reads_back() {
        supporting_reads_back(
            ("S-00001", "source"),
            &[],
            "Spec 1.",
            ("Spec 1.", "Spec 2."),
        );
    }

    #[test]
    fn mdw2_references_stay_references() {
        let m = stored(vec![
            block(
                "p-00001",
                "prose",
                DOC,
                "a",
                &[],
                "See {{c-00001|the claim}} and [x](y.md).",
            ),
            block(
                "c-00001",
                "claim",
                DOC,
                "b",
                &[],
                "A {{p-00001}} and \\{{literal}}.",
            ),
        ]);
        let text = unchanged(&m);
        let sent = edit(&text, "See ", "Do see ");
        let t = tree(&m, &sent);
        assert_eq!(
            changed(&t),
            vec![(
                "p-00001".to_string(),
                body("Do see {{c-00001|the claim}} and [x](y.md).")
            )]
        );
        // new blocks follow rdy_write's text rules too: nothing is escaped or rewritten
        let new = "## {{c-00001}} heading\n\n\
            New {{c-00001}} with [a](guide.md) and <https://x.test> ![i](https://x.test/i.png).\n\n\
            | a \\| b | {{p-00001}} |\n|---|---|\n| <b>x</b> | [s](#here) |\n\n\
            ```{{x}}\n{{code}}\n```\n\n[def]: ./x.md";
        let t = tree(
            &m,
            &edit(&text, "`/d-00000@", &format!("{new}\n\n`/d-00000@")),
        );
        let head = t.nodes.len() - 5;
        let under = format!("+{head}");
        assert_eq!(
            new_blocks(&t),
            vec![
                "- section [title=\"{{c-00001}} heading\"] ".to_string(),
                format!(
                    "{under} prose [] New {{{{c-00001}}}} with [a](guide.md) and <https://x.test> ![i](https://x.test/i.png)."
                ),
                format!(
                    "{under} table [columns=[\"a | b\",\"{{{{p-00001}}}}\"] rows=[[\"<b>x</b>\",\"[s](#here)\"]]] "
                ),
                format!("{under} code [lang=\"{{{{x}}}}\"] {{{{code}}}}"),
                format!("{under} prose [] [def]: ./x.md"),
            ]
        );
        let line = |needle: &str| {
            let all = edit(&text, "`/d-00000@", &format!("{new}\n\n`/d-00000@"));
            all.lines().position(|l| l.contains(needle)).unwrap() + 1
        };
        let rows: Vec<(usize, &str)> = t
            .unmapped
            .iter()
            .map(|r| (r.line, r.kind.as_str()))
            .collect();
        assert_eq!(
            rows,
            vec![
                (line("New {{"), "image"),
                (line("New {{"), "link"),
                (line("<b>x</b>"), "html"),
                (line("<b>x</b>"), "link"),
            ]
        );
    }

    #[test]
    fn mdw2_accepted_and_superseded_decisions_read_back() {
        let m = around(
            "D-00001",
            "decision",
            &[("statement", s("We ship.")), ("status", s("proposed"))],
            "Why.",
        );
        for status in ["accepted", "superseded", "partly superseded"] {
            let statuses = BTreeMap::from([(bid("D-00001"), status.to_string())]);
            let text = mw::render_doc(&pack(), &m, &bid(DOC), &statuses);
            assert!(
                text.contains(&format!("decision [{status}]: We ship.")),
                "{text}"
            );
            let t = mw::read_doc(&pack(), &m, &bid(DOC), &statuses, &text).unwrap();
            assert_eq!(changed(&t), vec![]);
            assert_eq!(new_blocks(&t), Vec::<String>::new());
            // the stored status is not what the read showed
            let e = parse(&m, &text).unwrap_err();
            assert!(e.message.contains("D-00001"), "{e:?}");
        }
    }

    fn two_paragraphs() -> Materialized {
        stored(vec![
            block("s-00001", "section", DOC, "a", &[("title", s("A"))], ""),
            block("p-00001", "prose", "s-00001", "a", &[], "One.\n\nTwo."),
            block("p-00002", "prose", DOC, "b", &[], "After."),
        ])
    }

    fn refusal(m: &Materialized, text: &str, message: &str, fix: &str) {
        let e = parse(m, text).expect_err(text);
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            ("E_BAD_INPUT", message, fix),
            "{text}"
        );
    }

    #[test]
    fn mdw2_a_lost_end_mark_is_refused() {
        let m = two_paragraphs();
        let text = unchanged(&m);
        refusal(
            &m,
            &edit(&text, "\n\n`/p-00001`", ""),
            "the end mark of p-00001 is missing",
            "keep the line `/p-00001` after the block's text, after a blank line",
        );
        refusal(
            &m,
            &edit(&text, "\n\n`/s-00001`", ""),
            "the end mark of s-00001 is missing",
            "keep the line `/s-00001` after the last block of the section, after a blank line",
        );
    }

    #[test]
    fn mdw2_a_section_body_is_refused() {
        let m = stored(vec![block(
            "s-00001",
            "section",
            DOC,
            "a",
            &[("title", s("A"))],
            "A body.",
        )]);
        refusal(
            &m,
            &render(&m),
            "section s-00001 has a body, which a markdown write cannot carry",
            "change this doc with create, update, move and delete ops",
        );
    }

    #[test]
    fn mdw2_crlf_reads_as_lf() {
        let m = two_paragraphs();
        let text = render(&m).replace('\n', "\r\n");
        let t = tree(&m, &text);
        assert_eq!(changed(&t), vec![]);
        assert_eq!(new_blocks(&t), Vec::<String>::new());
        let t = tree(&m, &edit(&text, "Two.", "Two\r\nlines."));
        assert_eq!(changed(&t)[0].1, body("One.\n\nTwo\nlines."));
    }

    #[test]
    fn mdw2_a_list_after_an_anchor_stays_one_block() {
        let m = around("p-00001", "prose", &[], "- a\n- b");
        let text = unchanged(&m);
        assert!(!text.contains("`/p-00001`"), "{text}");
        let t = tree(&m, &edit(&text, "- b", "- b\n\n- c\n  more"));
        assert_eq!(changed(&t)[0].1, body("- a\n- b\n\n- c\n  more"));
        assert_eq!(new_blocks(&t), Vec::<String>::new());
        // a paragraph after it is a new block
        let t = tree(&m, &edit(&text, "- b", "- b\n\nNew."));
        assert_eq!(changed(&t), vec![]);
        assert_eq!(new_blocks(&t), ["s-00001 prose [] New."]);
    }

    #[test]
    fn mdw2_an_id_in_a_body_is_text() {
        let body_text = "See `p-00002` and `c-99999`.\n`p-00002` again\n\n- `p-00002` in a list\n\n> `p-00002` quoted";
        let m = stored(vec![
            block("p-00001", "prose", DOC, "a", &[], body_text),
            block("p-00002", "prose", DOC, "b", &[], "`p-00001`, then."),
        ]);
        unchanged(&m);
        // a word with the shape of an id and no type of the pack is text
        let text = render(&stored(vec![]));
        let t = tree(
            &stored(vec![]),
            &edit(&text, "\n\n", "\n\n`npm-cache` is kept.\n\n"),
        );
        assert_eq!(new_blocks(&t), ["- prose [] `npm-cache` is kept."]);
        // inside a block with an end mark, a block that starts with an anchor is its text
        let m = two_paragraphs();
        let t = tree(
            &m,
            &edit(&render(&m), "Two.", "`c-99999` two.\n\n`p-00002` three."),
        );
        assert_eq!(
            changed(&t)[0].1,
            body("One.\n\n`c-99999` two.\n\n`p-00002` three.")
        );
    }

    #[test]
    fn mdw2_an_added_end_mark_closes_its_block() {
        let m = around("p-00001", "prose", &[], "Old.");
        let text = unchanged(&m);
        let t = tree(
            &m,
            &edit(
                &text,
                "Old.",
                "Old.\n\n## Part\n\n`c-99999` more.\n\n`/p-00001`",
            ),
        );
        assert_eq!(changed(&t)[0].1, body("Old.\n\n## Part\n\n`c-99999` more."));
        assert_eq!(new_blocks(&t), Vec::<String>::new());
        assert_eq!(t.unmapped, vec![]);
    }

    #[test]
    fn mdw2_an_anchor_alone_takes_the_block_after_it() {
        let m = around("p-00001", "prose", &[], "Old.");
        let text = unchanged(&m);
        let t = tree(
            &m,
            &edit(&text, "`p-00001` Old.", "`p-00001`\n\nMoved down."),
        );
        assert_eq!(changed(&t)[0].1, body("Moved down."));
        // an empty body has an end mark, so what follows the mark is new
        let m = around("v-00001", "value", &[("name", s("n"))], "");
        let text = unchanged(&m);
        let t = tree(&m, &edit(&text, "`/v-00001`", "`/v-00001`\n\nNew."));
        assert_eq!(changed(&t), vec![]);
        assert_eq!(new_blocks(&t), ["s-00001 prose [] New."]);
        // a body that starts with blank lines reads back, whatever follows them
        for late in ["# H", "`p-99999` x", "`/p-00001`"] {
            unchanged(&around("p-00001", "prose", &[], &format!("\n\n{late}")));
        }
        unchanged(&around("p-00001", "prose", &[], "\n\nLate."));
        unchanged(&around("p-00001", "prose", &[], "    indented\n\n\n"));
    }

    #[test]
    fn mdw2_a_cut_text_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        let cut = "the Markdown text holds a cut mark, `!p-00001`: the read cut that block";
        refusal(
            &m,
            &edit(&text, "After.", "After.\n\n`!p-00001`"),
            cut,
            ONE_PAGE,
        );
        let head = text.split("\n\n`/p-00001`").next().unwrap();
        refusal(&m, &format!("{head}\n\n`!p-00001`"), cut, ONE_PAGE);
    }

    #[test]
    fn mdw2_a_text_without_the_doc_end_mark_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        let missing = "the Markdown text does not end with the end mark of doc d-00000";
        let (body_part, mark) = text.rsplit_once("\n\n").unwrap();
        refusal(&m, body_part, missing, ONE_PAGE);
        refusal(&m, &format!("{body_part}\n{mark}"), missing, ONE_PAGE);
        refusal(&m, &format!("{text}\n\nMore."), missing, ONE_PAGE);
        refusal(
            &m,
            &text.replace("`/d-00000@", "`/d-00001@"),
            missing,
            ONE_PAGE,
        );
        refusal(&m, "", missing, ONE_PAGE);
        let e = mw::sent_digest(&bid(DOC), body_part).unwrap_err();
        assert_eq!((e.message.as_str(), e.fix.as_str()), (missing, ONE_PAGE));
    }

    #[test]
    fn mdw2_a_text_without_the_title_line_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        let title = "the Markdown text does not start with the title line of doc d-00000";
        let fix = "keep the first line of the read, `# <title> {#d-00000}`";
        refusal(&m, &edit(&text, "# Guide {#d-00000}\n\n", ""), title, fix);
        refusal(
            &m,
            &edit(&text, "# Guide {#d-00000}", "# Guide"),
            title,
            fix,
        );
        refusal(&m, &edit(&text, "# Guide", "## Guide"), title, fix);
        refusal(&m, &format!("Intro.\n\n{text}"), title, fix);
    }

    #[test]
    fn mdw2_an_anchor_given_twice_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        let fix = "keep one anchor for each block; a block with no anchor is new";
        for again in ["`p-00002` Copy.", "## A {#s-00001}", "# Guide {#d-00000}"] {
            let id = if again.contains("p-00002") {
                "p-00002"
            } else if again.contains("s-00001") {
                "s-00001"
            } else {
                DOC
            };
            refusal(
                &m,
                &edit(&text, "After.", &format!("After.\n\n{again}")),
                &format!("anchor {id} is given twice"),
                fix,
            );
        }
    }

    #[test]
    fn mdw2_an_anchor_that_is_not_in_the_doc_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        let fix = "remove the anchor: a block with no anchor is new";
        for (again, id) in [
            ("`p-99999` Copy.", "p-99999"),
            ("## B {#s-99999}", "s-99999"),
            ("> `D-99999` decision [accepted]: x", "D-99999"),
        ] {
            refusal(
                &m,
                &edit(&text, "After.", &format!("After.\n\n{again}")),
                &format!("anchor {id} is not in doc d-00000"),
                fix,
            );
        }
    }

    #[test]
    fn mdw2_an_end_mark_with_no_open_anchor_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        let fix = "keep each end mark after its block or section, or remove the line";
        for (from, to, mark) in [
            ("After.", "After.\n\n`/p-99999`", "`/p-99999`"),
            ("After.", "After.\n\n`/s-00001`", "`/s-00001`"),
            ("After.", "After.\n\nMore.\n\n`/p-00001`", "`/p-00001`"),
            (
                "After.",
                "After.\n\n`/d-00000@0123456789ab`",
                "`/d-00000@0123456789ab`",
            ),
            ("`p-00002` After.", "After.\n\n`/p-00002`", "`/p-00002`"),
            ("## A {#s-00001}", "## A", "`/s-00001`"),
            // a heading has closed the section before its mark
            ("\n\n`/s-00001`", "\n\n## B\n\n`/s-00001`", "`/s-00001`"),
        ] {
            refusal(
                &m,
                &edit(&text, from, to),
                &format!("end mark {mark} has no open anchor"),
                fix,
            );
        }
    }

    #[test]
    fn mdw2_an_anchor_in_the_wrong_form_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        refusal(
            &m,
            &edit(&text, "## A {#s-00001}\n\n", "`s-00001` A\n\n"),
            "the text of s-00001 does not have the read's form for type section",
            "keep the form of the read for that block, or remove its anchor to replace it",
        );
        refusal(
            &m,
            &edit(&text, "`p-00002` After.", "## After {#p-00002}"),
            "the text of p-00002 does not have the read's form for type prose",
            "keep the form of the read for that block, or remove its anchor to replace it",
        );
        for (id, kind, fields, from, to) in [
            ("t-00001", "term", vec![("name", s("n"))], "**n**", "n"),
            ("cd-00001", "code", vec![], "x\n```", "x"),
            (
                "tb-00001",
                "table",
                vec![("columns", list(&["a"]))],
                "| --- |",
                "| a |",
            ),
            ("fg-00001", "figure", vec![("alt", s("x"))], "![x]", "x"),
        ] {
            let body_text = if kind == "term" || kind == "code" {
                "x"
            } else {
                ""
            };
            let m = around(id, kind, &fields, body_text);
            refusal(
                &m,
                &edit(&render(&m), from, to),
                &format!("the text of {id} does not have the read's form for type {kind}"),
                "keep the form of the read for that block, or remove its anchor to replace it",
            );
        }
    }

    #[test]
    fn mdw2_a_new_block_of_a_supporting_type_is_refused() {
        let pack = rdy_schema::PackSet::with_builtin()
            .resolve("rdy-standard")
            .map(|mut p| {
                p.block_types.get_mut("code").unwrap().class =
                    Some(rdy_schema::TypeClass::Supporting);
                p
            })
            .unwrap();
        let m = stored(vec![]);
        let text = edit(&render(&m), "\n\n", "\n\n```\nx\n```\n\n");
        let e = mw::read_doc(&pack, &m, &bid(DOC), &BTreeMap::new(), &text).unwrap_err();
        assert_eq!(
            e.message,
            "the new text at line 3 holds a code block, a supporting type"
        );
    }

    #[test]
    fn mdw2_nesting_past_128_is_refused() {
        let m = two_paragraphs();
        let text = render(&m);
        let deep = format!("{}x", "> ".repeat(129));
        for to in [format!("After.\n\n{deep}"), deep.clone()] {
            let e = parse(&m, &edit(&text, "After.", &to)).unwrap_err();
            assert_eq!(
                (e.code, e.message.as_str(), e.fix.as_str()),
                (
                    "E_LIMIT",
                    "Markdown write exceeds Parser nesting: 128",
                    "split the doc into smaller docs"
                )
            );
        }
        // a level under the bound is read
        tree(
            &m,
            &edit(&text, "After.", &format!("{}x", "> ".repeat(120))),
        );
    }

    /// A doc with a block of most forms.
    fn mixed() -> Materialized {
        stored(vec![
            block("p-00001", "prose", DOC, "a", &[], "One.\n\nTwo ☕ é."),
            block("s-00001", "section", DOC, "b", &[("title", s("A"))], ""),
            block(
                "t-00001",
                "term",
                "s-00001",
                "a",
                &[("name", s("n"))],
                "Body.",
            ),
            block(
                "s-00002",
                "section",
                "s-00001",
                "b",
                &[("title", s("B"))],
                "",
            ),
            block(
                "f-00001",
                "flow",
                "s-00002",
                "a",
                &[("name", s("f")), ("steps", list(&["x", "y"]))],
                "Tail.",
            ),
            block(
                "tb-00001",
                "table",
                "s-00001",
                "c",
                &[
                    ("columns", list(&["a", "b"])),
                    ("rows", FieldValue::List(vec![list(&["1", "2"])])),
                ],
                "",
            ),
            block("cd-00001", "code", DOC, "c", &[("lang", s("sh"))], "a\n\nb"),
            block(
                "dg-00001",
                "diagram",
                DOC,
                "d",
                &[("lang", s("d2")), ("alt", s("alt"))],
                "a->b",
            ),
            block(
                "D-00001",
                "decision",
                DOC,
                "e",
                &[("statement", s("S.")), ("options", list(&["o"]))],
                "W.",
            ),
            block(
                "fg-00001",
                "figure",
                DOC,
                "f",
                &[("alt", s("x")), ("blob", s("b")), ("media_type", s("m"))],
                "",
            ),
        ])
    }

    #[test]
    fn mdw2_hostile_cuts_and_joins_never_panic() {
        let m = mixed();
        let text = unchanged(&m);
        let inner: String = {
            let (_, rest) = text.split_once('\n').unwrap();
            rest.rsplit_once('\n').unwrap().0.to_string()
        };
        let extra = [
            "`",
            "```",
            "~~~",
            "\n",
            "\n\n",
            "|",
            "> ",
            "- ",
            "1. ",
            "# ",
            "{#",
            "}",
            "**",
            "](",
            "![",
            "<!--",
            "`/",
            "`!",
            "[a]: b",
            "`p-00001`",
            "`/p-00001`",
            "`/s-00001`",
            "`p-00001` ",
            "## H {#s-00001}",
            "\r\n",
            "\t",
            "    ",
            "é☕",
            "\\",
            "{{",
        ];
        // xorshift64: the same cuts on every run
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n.max(1) as u64) as usize
        };
        let (mut trees, mut refusals) = (0, 0);
        for round in 0..6000 {
            let mut chars: Vec<char> = inner.chars().collect();
            for _ in 0..1 + next(4) {
                let at = next(chars.len() + 1);
                let to = (at + next(60)).min(chars.len());
                match next(4) {
                    0 => {
                        chars.drain(at..to);
                    }
                    1 => {
                        let piece: Vec<char> = extra[next(extra.len())].chars().collect();
                        chars.splice(at..at, piece);
                    }
                    2 => {
                        let piece: Vec<char> = chars[at..to].to_vec();
                        let into = next(chars.len() + 1);
                        chars.splice(into..into, piece);
                    }
                    _ => {
                        let piece: Vec<char> = chars.drain(at..to).collect();
                        let into = next(chars.len() + 1);
                        chars.splice(into..into, piece);
                    }
                }
            }
            let joined: String = chars.into_iter().collect();
            // most rounds keep the frame, so the walk is reached; some cut it too
            let sent = if round % 10 == 0 {
                let mut cut = next(joined.len() + 1);
                while !joined.is_char_boundary(cut) {
                    cut -= 1;
                }
                format!("{}{}", &joined[cut..], &text[..next(40)])
            } else {
                framed(&text, &joined)
            };
            match parse(&m, &sent) {
                Ok(_) => trees += 1,
                Err(e) => {
                    assert!(
                        ["E_BAD_INPUT", "E_LIMIT"].contains(&e.code),
                        "{e:?}\n{sent}"
                    );
                    refusals += 1;
                }
            }
        }
        assert!(trees > 100 && refusals > 100, "{trees} {refusals}");
    }

    #[test]
    fn mdw2_long_new_text_is_split_as_the_mapping_splits_it() {
        let m = stored(vec![]);
        let long = "word ".repeat(400);
        let defs = "[a]: ./x.md\n".repeat(60);
        let fence = format!("```\n{}```", "line\n\n".repeat(200));
        let new = format!("{long}\n\n{defs}\n{fence}\n\n## H\n{long}\n\n{defs}");
        let text = edit(&render(&m), "\n\n", &format!("\n\n{new}\n\n"));
        let kinds: Vec<String> = new_blocks(&tree(&m, &text))
            .iter()
            .map(|b| b.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            kinds,
            [
                "- prose",
                "- prose",
                "- code",
                "- section",
                "+3 prose",
                "+3 prose"
            ]
        );
    }

    #[test]
    fn mdw2_a_new_title_or_cell_keeps_a_leading_escape() {
        let m = stored(vec![]);
        let new = "## \\*x\\*\n\n| \\*a | b \\* |\n|---|---|\n| \\_c_ | d |";
        let text = edit(&render(&m), "\n\n", &format!("\n\n{new}\n\n"));
        assert_eq!(
            new_blocks(&tree(&m, &text)),
            [
                "- section [title=\"\\\\*x\\\\*\"] ",
                "+0 table [columns=[\"\\\\*a\",\"b \\\\*\"] rows=[[\"\\\\_c_\",\"d\"]]] ",
            ]
        );
    }

    /// The renderer the parser checks against is the read itself.
    #[test]
    fn mdw2_the_rendered_doc_is_the_markdown_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
        let session = Session::agent("agent:w".into(), Some("w".into()), Role::Writer).unwrap();
        let ops: Value = json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "guide", "title": "Guide", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "A"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$s", "body": "One.\n\nTwo."},
            {"op": "create", "type": "section", "id": "$t", "parent": "$s", "fields": {"title": "B"}},
            {"op": "create", "type": "flow", "parent": "$t", "fields": {"name": "f", "steps": ["x", "y"]}},
            {"op": "create", "type": "decision", "parent": "$s", "fields": {"statement": "S.", "kind": "product", "status": "proposed"}, "body": "W."},
            {"op": "create", "type": "table", "parent": "$d", "fields": {"columns": ["a|b"], "rows": [["1"]]}},
            {"op": "create", "type": "code", "parent": "$d", "fields": {"lang": "sh"}, "body": "ls"},
        ]);
        let written = r
            .write(
                &session,
                WriteRequest {
                    view: "w".into(),
                    ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
                    justification: None,
                    message: String::new(),
                },
            )
            .unwrap();
        let doc = bid(&written.created["$d"]);
        let read = r.read();
        let scope = Scope::View("w".into());
        let entries =
            rdy_engine::tool_reads::read_entries_at(&read, doc.as_str(), &scope, "markdown", None)
                .unwrap();
        let marks = entries.marks.unwrap();
        let want: Vec<String> = entries
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| format!("{e}{}", marks.get(&i).map_or("", String::as_str)))
            .collect();
        let m = read.materialized(&scope).unwrap();
        let graph = read.graph(&scope).unwrap();
        let statuses: BTreeMap<BlockId, String> = m
            .ids()
            .filter_map(|id| {
                let status = serde_json::to_value(graph.status(id)?).ok()?;
                Some((id.clone(), status["status"].as_str()?.to_string()))
            })
            .collect();
        let got = mw::render_doc(read.pack(), &m, &doc, &statuses);
        assert_eq!(got, want.join("\n\n"));
        let t = mw::read_doc(read.pack(), &m, &doc, &statuses, &got).unwrap();
        assert_eq!(changed(&t), vec![]);
        assert_eq!(new_blocks(&t), Vec::<String>::new());
    }
}
