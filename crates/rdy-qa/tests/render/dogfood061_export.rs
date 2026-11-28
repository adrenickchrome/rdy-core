//! r616 (D-JXBMC, D-ZP4D2, D-5CVWB, D-CWC91): a profile's print reads a view or a proposal version
//! as its live site does; an emptied section leaves every publication surface; and a Markdown
//! export counts the supporting blocks it leaves out, in every layout, for `rdy_export` and
//! `rdy export` alike. The count reads the selected state that supplied the export: a profile
//! never counts a block it did not select.
use rdy_engine::{E_BAD_INPUT, E_PUBLICATION_REFERENCE, Rdy, ReadState};
use rdy_qa::daemon::{Served, short_tempdir};
use rdy_qa::fixtures::{land, write, writer};
use rdy_qa::mcp::McpClient;
use rdy_render::build_profile_site;
use rdy_render::print::{
    self, ExportLayout, ExportOptions, Format, Layout, PrintSummary, SupportingOmitted,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The line `rdy export` adds when a Markdown export leaves supporting blocks out.
fn omitted_line(decisions: usize, other: usize) -> String {
    format!(
        "not exported: {decisions} decisions, {other} other supporting blocks; rdy dump keeps them"
    )
}

/// The four Markdown outputs: the plain tree, MkDocs, TechDocs and the single file.
const LAYOUTS: [(&str, Option<&str>); 4] = [
    ("plain", None),
    ("mkdocs", Some("mkdocs")),
    ("techdocs", Some("techdocs")),
    ("single", Some("single")),
];

/// Writes `ops` to `view` as the writer; returns each `$name` with the id it made.
fn put(r: &mut Rdy, view: &str, ops: Value) -> BTreeMap<String, String> {
    let w = write(r, view, ops).unwrap_or_else(|e| panic!("write to {view}: {e}"));
    w.created
        .iter()
        .map(|(k, v)| (k.clone(), v.to_string()))
        .collect()
}

/// A supporting-only part of a doc: two decisions, a question and a source under `parent`.
fn supporting(parent: &str, tag: &str, decisions: usize) -> Vec<Value> {
    let mut ops: Vec<Value> = (0..decisions)
        .map(|n| {
            json!({"op": "create", "type": "decision", "id": format!("$d{tag}{n}"), "parent": parent,
                "fields": {"statement": format!("Ruling {tag}{n}."), "status": "proposed"}})
        })
        .collect();
    ops.push(
        json!({"op": "create", "type": "question", "id": format!("$q{tag}"), "parent": parent,
        "fields": {"prompt": format!("Question {tag}?")}}),
    );
    ops.push(json!({"op": "create", "type": "source", "id": format!("$s{tag}"), "parent": parent,
        "fields": {"title": format!("Source {tag}"), "kind": "spec", "locator": format!("spec/{tag}.md")}}));
    ops
}

/// The project every profile test reads: `guide` (selected by `pub`) holds a section with prose,
/// two decisions, a question and a source; `plain` (selected by `bare`) holds prose alone;
/// `private` holds supporting blocks no profile selects; `admin` holds the profiles. Landed.
fn seed(r: &mut Rdy) -> BTreeMap<String, String> {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$guide", "fields": {"name": "guide", "title": "Guide page", "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$usage", "parent": "$guide", "fields": {"title": "Usage"}}),
        json!({"op": "create", "type": "prose", "parent": "$usage", "body": "Usage words."}),
        json!({"op": "create", "type": "doc", "id": "$plain", "fields": {"name": "plain", "title": "Plain page", "doc_type": "page"}}),
        json!({"op": "create", "type": "prose", "parent": "$plain", "body": "Plain words."}),
        json!({"op": "create", "type": "doc", "id": "$private", "fields": {"name": "private", "title": "Private page", "doc_type": "page"}}),
        json!({"op": "create", "type": "prose", "parent": "$private", "body": "Private words."}),
        json!({"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin page", "doc_type": "page"}}),
    ];
    ops.extend(supporting("$usage", "g", 2));
    ops.extend(supporting("$private", "p", 1));
    let mut ids = put(r, "w1", Value::Array(ops));
    land(r, "w1").expect("land the docs");
    let more = put(
        r,
        "admin",
        json!([
            {"op": "create", "type": "publication_profile", "id": "$pub", "parent": ids["$admin"],
             "fields": {"key": "pub", "title": "Public guide", "audience": "public", "select": [ids["$guide"]]}},
            {"op": "create", "type": "publication_profile", "id": "$bare", "parent": ids["$admin"],
             "fields": {"key": "bare", "title": "Bare page", "audience": "public", "select": [ids["$plain"]]}}
        ]),
    );
    ids.extend(more);
    land(r, "admin").expect("land the profiles");
    ids
}

/// The project of one doc with supporting blocks and no profile, for the exports of a source.
fn seed_solo(r: &mut Rdy) {
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$solo", "fields": {"name": "solo", "title": "Solo page", "doc_type": "page"}}),
        json!({"op": "create", "type": "prose", "parent": "$solo", "body": "Solo words."}),
    ];
    ops.extend(supporting("$solo", "s", 1));
    put(r, "w1", Value::Array(ops));
    land(r, "w1").expect("land the solo doc");
}

/// Every file under `p` (or `p` itself) by its path relative to `p`, with its bytes.
fn tree(p: &Path) -> BTreeMap<String, Vec<u8>> {
    if p.is_file() {
        return BTreeMap::from([(String::new(), std::fs::read(p).unwrap())]);
    }
    let mut out = BTreeMap::new();
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let f = e.unwrap().path();
            if f.is_dir() {
                stack.push(f);
            } else {
                let rel = f
                    .strip_prefix(p)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read(&f).unwrap());
            }
        }
    }
    out
}

/// The names under `dir`, one level, to see that nothing was staged.
fn entries(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// Whether every file of `files` is free of the words a receipt would add.
fn holds_no_receipt(files: &BTreeMap<String, Vec<u8>>) -> bool {
    files.values().all(|b| {
        let t = String::from_utf8_lossy(b);
        !t.contains("not exported") && !t.contains("supporting_omitted") && !t.contains("rdy dump")
    })
}

/// The Markdown print of `profile` (or of the full source) at `scope` at `out`, as the engine
/// writes it, in the layout named by `layout`.
fn export_md(
    st: &ReadState,
    scope: &str,
    profile: Option<&str>,
    out: &Path,
    layout: Option<&str>,
) -> Result<PrintSummary, rdy_engine::RdyError> {
    let layout = layout.map(|l| match l {
        "mkdocs" => ExportLayout::Tree(Layout::Mkdocs),
        "techdocs" => ExportLayout::Tree(Layout::Techdocs),
        _ => ExportLayout::Single,
    });
    let opts = ExportOptions {
        layout,
        assets: None,
    };
    match profile {
        Some(p) => print::export_profile_with(st, scope, p, out, Format::Md, &opts),
        None => {
            let s = st.resolve_read_scope(scope, None)?;
            print::export_with(st, &s, out, Format::Md, &opts)
        }
    }
}

fn counts(v: &Value) -> Value {
    v["supporting_omitted"].clone()
}

fn omitted(decisions: usize, other: usize) -> Value {
    json!({"decisions": decisions, "other": other})
}

/// The reply of `rdy_export` and the reply and text of `rdy export` for one request: the files
/// the two wrote are the same.
fn both(
    s: &Served,
    c: &mut McpClient,
    scratch: &Path,
    name: &str,
    format: &str,
    layout: Option<&str>,
    profile: Option<&str>,
) -> (Value, String, BTreeMap<String, Vec<u8>>) {
    let ext = if format == "md" && layout == Some("single") {
        ".md"
    } else if format == "md" {
        ""
    } else {
        ".bin"
    };
    let cli = scratch.join(format!("cli-{name}{ext}"));
    let tool = scratch.join(format!("mcp-{name}{ext}"));
    let mut args = vec!["export", "--out", cli.to_str().unwrap(), "--format", format];
    if let Some(l) = layout {
        args.extend(["--layout", l]);
    }
    if let Some(p) = profile {
        args.extend(["--profile", p]);
    }
    let text_out = s.rdy(&args);
    assert!(
        text_out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text = String::from_utf8_lossy(&text_out.stdout).into_owned();
    // the structured reply comes from the tool; the CLI's own JSON is checked for the same field
    let mut p = json!({"out": tool.to_str().unwrap(), "format": format});
    if let Some(l) = layout {
        p["layout"] = json!(l);
    }
    if let Some(pr) = profile {
        p["profile"] = json!(pr);
    }
    let v = c.call("rdy_export", p).ok();
    let (a, b) = (tree(&cli), tree(&tool));
    assert!(!a.is_empty(), "{name}: files");
    assert!(a == b, "{name}: the CLI and the tool write the same bytes");
    (v, text, a)
}

/// A daemon over `seed`'s project with one MCP session.
fn served_with(seed: impl FnOnce(&Path)) -> (Served, McpClient) {
    let s = Served::seeded(seed);
    let mut c = McpClient::start_proxy(&s);
    c.call(
        "rdy_session",
        json!({"actor": "agent:a", "run": "a", "role": "writer"}),
    )
    .ok();
    (s, c)
}

// --- the tests -----------------------------------------------------------------------------------

/// A section the filter empties, a section of supporting blocks alone and a section with a
/// planned child alone leave the navigation, the search index, the permalinks, the derived
/// links, the HTML and the Markdown of one selection; the section that keeps a shown block stays
/// on every one of them.
#[test]
fn r616_hidden_sections_leave_every_publication_surface() {
    let dir = short_tempdir();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let ids = put(
        &mut r,
        "w1",
        json!([
            {"op": "create", "type": "doc", "id": "$doc", "fields": {"name": "page", "title": "The page", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$gone", "parent": "$doc", "fields": {"title": "EMPTIEDHEAD"}},
            {"op": "create", "type": "prose", "parent": "$gone", "body": "PLANNEDWORDS", "fields": {"planned": true}},
            {"op": "create", "type": "section", "id": "$sup", "parent": "$doc", "fields": {"title": "SUPPORTHEAD"}},
            {"op": "create", "type": "decision", "parent": "$sup", "fields": {"statement": "SUPPORTWORDS", "status": "proposed"}},
            {"op": "create", "type": "section", "id": "$kept", "parent": "$doc", "fields": {"title": "KEPTHEAD"}},
            {"op": "create", "type": "prose", "parent": "$kept", "body": "KEPTWORDS"},
            {"op": "create", "type": "prose", "parent": "$kept", "body": "PLANNEDTWO", "fields": {"planned": true}},
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin page", "doc_type": "page"}}
        ]),
    );
    let link = format!("See {{{{{}}}}} and {{{{{}}}}}.", ids["$gone"], ids["$sup"]);
    put(
        &mut r,
        "w1",
        json!([{"op": "create", "type": "prose", "parent": ids["$kept"], "body": link}]),
    );
    land(&mut r, "w1").expect("land the docs");
    put(
        &mut r,
        "admin",
        json!([{"op": "create", "type": "publication_profile", "parent": ids["$admin"],
            "fields": {"key": "hide", "title": "Hiding", "audience": "org", "planned": "hide",
                "select": [ids["$doc"]]}}]),
    );
    land(&mut r, "admin").expect("land the profile");
    let st = r.read();

    // the site: no file name or byte holds a hidden section, its id, its words or its permalink
    let site = build_profile_site(&st, "canon", "hide").unwrap();
    let hidden = [
        "EMPTIEDHEAD",
        "SUPPORTHEAD",
        "PLANNEDWORDS",
        "SUPPORTWORDS",
        ids["$gone"].as_str(),
        ids["$sup"].as_str(),
    ];
    for word in hidden {
        for (path, bytes) in &site.files {
            assert!(!path.contains(word), "{word} names {path}");
            assert!(
                !String::from_utf8_lossy(bytes).contains(word),
                "{word} is in {path}"
            );
        }
    }
    let page = String::from_utf8(site.files["page.html"].clone()).unwrap();
    assert!(
        page.contains("KEPTHEAD") && page.contains("KEPTWORDS"),
        "{page}"
    );
    assert!(
        String::from_utf8_lossy(&site.files["search-index.json"]).contains("KEPTWORDS"),
        "the kept words are searched"
    );
    assert!(
        site.files
            .contains_key(&format!("go/{}.html", ids["$kept"]))
    );
    // a reference to a hidden section reads as its words, and links nowhere
    assert!(page.contains("unavailable reference"), "{page}");

    // the prints: the single HTML file and the Markdown, on the same selection
    let base = short_tempdir();
    let html = base.path().join("out.html");
    print::export_profile(&st, "canon", "hide", &html, Format::Html, None).unwrap();
    let html = std::fs::read_to_string(&html).unwrap();
    let md = base.path().join("out-md");
    print::export_profile(&st, "canon", "hide", &md, Format::Md, None).unwrap();
    let md = tree(&md);
    for word in ["EMPTIEDHEAD", "SUPPORTHEAD", "PLANNEDWORDS", "SUPPORTWORDS"] {
        assert!(!html.contains(word), "html: {word}");
        for (path, bytes) in &md {
            assert!(
                !String::from_utf8_lossy(bytes).contains(word),
                "md: {word} is in {path}"
            );
        }
    }
    assert!(html.contains("KEPTHEAD") && html.contains("KEPTWORDS"));
    assert!(
        md.values()
            .any(|b| String::from_utf8_lossy(b).contains("KEPTHEAD"))
    );
}

/// A profile prints a view's current words and a proposal version's words: the view moves with
/// an edit, the version does not, and canon keeps its own. The scope text reads as the live site
/// reads it, and an in-flight scope is refused with the export's own words.
#[test]
fn r616_profile_export_accepts_view_and_proposal() {
    let dir = short_tempdir();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let ids = seed(&mut r);
    let usage = ids["$usage"].clone();
    let words = put(
        &mut r,
        "draft",
        json!([{"op": "create", "type": "prose", "id": "$extra", "parent": usage, "body": "DRAFTWORDS"}]),
    )["$extra"]
        .clone();
    let proposal = {
        rdy_qa::intake::answer_open_items(&mut r, &writer(), "draft");
        r.propose(
            &writer(),
            "draft",
            "Draft",
            rdy_qa::intake::summary_for(&r, "draft"),
        )
        .expect("propose the draft")
        .r#ref
    };
    // a later edit of the view: the version keeps what it held
    put(
        &mut r,
        "draft",
        json!([{"op": "update", "id": words, "body": "LATERWORDS"}]),
    );
    let st = r.read();
    let base = short_tempdir();
    let read = |scope: &str, n: &str| -> String {
        let out = base.path().join(n);
        export_md(&st, scope, Some("pub"), &out, None).unwrap_or_else(|e| panic!("{scope}: {e}"));
        tree(&out)
            .values()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect()
    };
    let canon = read("canon", "canon");
    let view = read("view:draft", "view");
    let by_name = read("draft", "name");
    let version = read(&format!("proposal:{proposal}"), "prop");
    assert!(canon.contains("Usage words.") && !canon.contains("DRAFTWORDS"));
    assert!(
        view.contains("LATERWORDS") && !view.contains("DRAFTWORDS"),
        "{view}"
    );
    assert_eq!(by_name, view, "a view name reads as view:<name>");
    assert!(
        version.contains("DRAFTWORDS") && !version.contains("LATERWORDS"),
        "the proposal version never moves: {version}"
    );

    // the scopes the live site refuses stay refused, with the export's own words
    let e = export_md(
        &st,
        "inflight",
        Some("pub"),
        &base.path().join("inflight"),
        None,
    )
    .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT);
    assert!(e.message.contains("inflight is an analysis scope"), "{e}");
    let e = export_md(
        &st,
        "view:nope",
        Some("pub"),
        &base.path().join("nope"),
        None,
    )
    .unwrap_err();
    assert!(e.message.contains("no view"), "{e}");
    assert!(!base.path().join("inflight").exists() && !base.path().join("nope").exists());
}

/// A public profile whose reference check is blocked still refuses every output before an asset
/// is read or a path is staged, in a view and a proposal as in canon.
#[test]
fn r616_blocked_public_export_stages_nothing() {
    let dir = short_tempdir();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let ids = seed(&mut r);
    // the draft makes a guide page refer to the private page, which `pub` does not select
    put(
        &mut r,
        "draft",
        json!([{"op": "create", "type": "prose", "parent": ids["$usage"],
            "body": format!("See {{{{{}}}}}.", ids["$private"])}]),
    );
    let st = r.read();
    let base = short_tempdir();
    let before = entries(base.path());
    for (name, layout) in LAYOUTS {
        let out = base.path().join(format!("out-{name}"));
        let e = export_md(&st, "view:draft", Some("pub"), &out, layout).unwrap_err();
        assert_eq!(e.code, E_PUBLICATION_REFERENCE, "{name}: {e}");
        assert_eq!(
            e.message, "Public profile has 1 references outside its selection.",
            "{name}"
        );
        assert_eq!(entries(base.path()), before, "{name}: nothing staged");
    }
    for (format, file) in [(Format::Pdf, "out.pdf"), (Format::Html, "out.html")] {
        let out = base.path().join(file);
        let e = print::export_profile(&st, "view:draft", "pub", &out, format, None).unwrap_err();
        assert_eq!(e.code, E_PUBLICATION_REFERENCE, "{file}: {e}");
        assert_eq!(entries(base.path()), before, "{file}: nothing staged");
    }
}

/// Every Markdown output reports the supporting blocks it leaves out, through `rdy_export` and
/// `rdy export` alike: the decisions and every other supporting block counted apart, the zeroes
/// kept in the reply and left out of the text, no other format with a field, and no count in any
/// written file.
#[test]
fn r616_all_markdown_layouts_report_supporting_omitted() {
    let scratch = short_tempdir();
    let (s, mut c) = served_with(|p| {
        let mut r = Rdy::init(p, "rdy-standard").unwrap();
        seed(&mut r);
        r.close().unwrap();
    });
    // a profile: only the selected doc's supporting blocks
    for (name, layout) in LAYOUTS {
        let (v, text, files) = both(
            &s,
            &mut c,
            scratch.path(),
            &format!("pub-{name}"),
            "md",
            layout,
            Some("pub"),
        );
        assert_eq!(counts(&v), omitted(2, 2), "{name}: {v}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], omitted_line(2, 2), "{name}: {text}");
        assert!(lines[0].starts_with("exported "), "{name}: {text}");
        assert!(
            holds_no_receipt(&files),
            "{name}: no file holds the receipt"
        );
        // zero: nothing selected is supporting, so the reply keeps the zeroes and the text is silent
        let (v, text, files) = both(
            &s,
            &mut c,
            scratch.path(),
            &format!("bare-{name}"),
            "md",
            layout,
            Some("bare"),
        );
        assert_eq!(counts(&v), omitted(0, 0), "{name}: {v}");
        assert!(!text.contains("not exported"), "{name}: {text}");
        assert!(holds_no_receipt(&files), "{name}");
    }
    // the source of canon, in the three layouts that hold more than one doc: every supporting
    // block of the project (the two profiles are supporting blocks too)
    for (name, layout) in &LAYOUTS[..3] {
        let (v, text, _) = both(
            &s,
            &mut c,
            scratch.path(),
            &format!("src-{name}"),
            "md",
            *layout,
            None,
        );
        assert_eq!(counts(&v), omitted(3, 6), "{name}: {v}");
        assert_eq!(
            text.lines().nth(1),
            Some(omitted_line(3, 6).as_str()),
            "{name}: {text}"
        );
    }
    // no other format has the field
    for (format, name) in [("pdf", "p.pdf"), ("html", "p.html")] {
        let (v, text, _) = both(&s, &mut c, scratch.path(), name, format, None, Some("pub"));
        assert!(v.get("supporting_omitted").is_none(), "{format}: {v}");
        assert!(!text.contains("not exported"), "{format}: {text}");
    }
    drop(c);
    drop(s);

    // a source that holds one doc, with no profile: all four outputs
    let (s, mut c) = served_with(|p| {
        let mut r = Rdy::init(p, "rdy-standard").unwrap();
        seed_solo(&mut r);
        r.close().unwrap();
    });
    for (name, layout) in LAYOUTS {
        let (v, text, files) = both(
            &s,
            &mut c,
            scratch.path(),
            &format!("solo-{name}"),
            "md",
            layout,
            None,
        );
        assert_eq!(counts(&v), omitted(1, 2), "{name}: {v}");
        assert_eq!(
            text.lines().nth(1),
            Some(omitted_line(1, 2).as_str()),
            "{name}: {text}"
        );
        assert!(holds_no_receipt(&files), "{name}");
    }
}

/// A profile's count and files read the profile's selected state alone: supporting blocks of
/// docs it does not select, added later, change neither the counts nor one byte of any output,
/// while the count of the source of canon does grow. `rdy_export` and `rdy export` write what
/// the engine wrote before the blocks were added.
#[test]
fn r616_profile_counts_only_selected_supporting_blocks() {
    let scratch = short_tempdir();
    let kept = short_tempdir();
    let (s, mut c) = served_with(|p| {
        let mut r = Rdy::init(p, "rdy-standard").unwrap();
        let ids = seed(&mut r);
        let st = r.read();
        for (name, layout) in LAYOUTS {
            let out = kept.path().join(format!("before-{name}"));
            let sum = export_md(&st, "canon", Some("pub"), &out, layout).unwrap();
            assert_eq!(
                sum.supporting_omitted,
                Some(SupportingOmitted {
                    decisions: 2,
                    other: 2
                }),
                "{name}"
            );
        }
        let source = export_md(&st, "canon", None, &kept.path().join("src-before"), None).unwrap();
        assert_eq!(
            source.supporting_omitted,
            Some(SupportingOmitted {
                decisions: 3,
                other: 6
            })
        );
        drop(st);
        // more supporting blocks in the doc no profile selects, and a new doc of them
        let mut ops = supporting(&ids["$private"], "x", 3);
        ops.push(json!({"op": "create", "type": "doc", "id": "$more", "fields": {"name": "more", "title": "More page", "doc_type": "page"}}));
        put(&mut r, "w2", Value::Array(ops));
        land(&mut r, "w2").expect("land the private blocks");
        let st = r.read();
        for (name, layout) in LAYOUTS {
            let out = kept.path().join(format!("after-{name}"));
            let sum = export_md(&st, "canon", Some("pub"), &out, layout).unwrap();
            assert_eq!(
                sum.supporting_omitted,
                Some(SupportingOmitted {
                    decisions: 2,
                    other: 2
                }),
                "{name}: the count never moved"
            );
            assert!(
                tree(&out) == tree(&kept.path().join(format!("before-{name}"))),
                "{name}: the files never moved"
            );
        }
        let source = export_md(&st, "canon", None, &kept.path().join("src-after"), None).unwrap();
        assert_eq!(
            source.supporting_omitted,
            Some(SupportingOmitted {
                decisions: 6,
                other: 8
            }),
            "the source counts what it holds"
        );
        drop(st);
        r.close().unwrap();
    });
    for (name, layout) in LAYOUTS {
        let (v, text, files) = both(
            &s,
            &mut c,
            scratch.path(),
            &format!("d-{name}"),
            "md",
            layout,
            Some("pub"),
        );
        assert_eq!(counts(&v), omitted(2, 2), "{name}: {v}");
        assert_eq!(
            text.lines().nth(1),
            Some(omitted_line(2, 2).as_str()),
            "{name}: {text}"
        );
        assert!(
            files == tree(&kept.path().join(format!("before-{name}"))),
            "{name}: the tool and the CLI write what the engine wrote before the blocks were added"
        );
    }
    // an explicit canon scope reads as the default
    let tool = scratch.path().join("view-out");
    let v = c
        .call(
            "rdy_export",
            json!({"out": tool.to_str().unwrap(), "format": "md", "profile": "pub", "scope": "canon"}),
        )
        .ok();
    assert_eq!(counts(&v), omitted(2, 2), "{v}");
}
