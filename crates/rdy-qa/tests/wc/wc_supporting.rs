//! rf5 (D-Z8P09, n-QJ36D): findings and sources live only in the store. A checkout and a refresh
//! write neither, nor a link to one; an entry of either type put in a file by hand is refused
//! with the supporting diagnostic; a normal commit, deletions included, keeps both. The
//! Markdown print of the view shows neither, nor the store-only link to one.
use rdy_engine::{E_WC_INVALID, Rdy};
use rdy_qa::daemon::{Served, short_tempdir};
use rdy_qa::wc::*;
use serde_json::{Value, json};

struct Planted {
    finding: String,
    source: String,
}

/// The seeded project with a source and a finding under the intro's section, the finding quoting
/// the claim and citing the source, and the claim depending on the source.
fn planted() -> (Served, Seed, Planted) {
    let (s, seed) = seeded();
    let w = store_write(
        &s,
        "work",
        json!([
            {"op": "create", "type": "source", "id": "$src", "parent": seed.section,
             "fields": {"title": "Release 2", "kind": "release", "locator": "v2"}},
            {"op": "create", "type": "finding", "id": "$f", "parent": seed.section,
             "fields": {"statement": "The release changed retention.",
                        "evidence": [{"quote": format!("{{{{{}}}}} holds.", seed.claim)}, {"source": "{{$src}}"}]}},
            {"op": "update", "id": seed.claim, "links": {"depends_on": [{"target": "$src"}]}}
        ]),
    );
    let p = Planted {
        finding: w.created["$f"].clone(),
        source: w.created["$src"].clone(),
    };
    (s, seed, p)
}

/// The project's files hold neither block, nor a link to either.
fn files_clean(s: &Served, p: &Planted) {
    for rel in ["guides/intro.yaml", "notes.yaml"] {
        let text = read(s, rel);
        for id in [&p.finding, &p.source] {
            assert!(!text.contains(id.as_str()), "{rel} names {id}:\n{text}");
        }
        assert!(
            !text.contains("finding") && !text.contains("depends_on"),
            "{rel}:\n{text}"
        );
    }
}

/// Every `.md` file under `dir`, with its path relative to `dir`.
fn md_files(dir: &std::path::Path) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).expect("read dir") {
            let path = e.expect("entry").path();
            if path.is_dir() {
                todo.push(path);
            } else if path.extension().is_some_and(|x| x == "md") {
                let rel = path.strip_prefix(dir).unwrap().display().to_string();
                out.push((rel, std::fs::read_to_string(&path).expect("UTF-8")));
            }
        }
    }
    out.sort();
    out
}

/// The project's name as its pages show it, read in-process after stopping the daemon.
fn project_name(s: &Served) -> String {
    s.stop();
    let r = Rdy::open(s.dir.path()).expect("open");
    let name = r.read().project_name();
    r.close().expect("close");
    name
}

/// The first of `words` that the page `text` shows outside the project's name `project`. The
/// name comes from the project directory's random name, which can hold any short word.
fn first_shown<'a>(text: &str, project: &str, words: &[&'a str]) -> Option<&'a str> {
    let text = text.replace(project, " ");
    words.iter().copied().find(|w| text.contains(w))
}

/// The view's Markdown print (`rdy export --format md`) shows the claim the source and the
/// finding sit beside, and neither block, nor the claim's store-only link to the source: no id,
/// no statement, title, kind, locator, version or quote of either.
fn markdown_clean(s: &Served, p: &Planted, claim_body: &str) {
    let project = project_name(s);
    let scratch = short_tempdir();
    let out = scratch.path().join("md");
    ok(
        s,
        &[
            "export",
            "--out",
            out.to_str().unwrap(),
            "--format",
            "md",
            "--scope",
            "view:work",
        ],
    );
    let files = md_files(&out);
    assert!(
        files.iter().any(|(_, t)| t.contains(claim_body)),
        "the print shows the claim: {files:?}"
    );
    // the name set aside below is the one the print shows
    assert!(
        files.iter().any(|(_, t)| t.contains(&project)),
        "the print shows {project:?}: {files:?}"
    );
    for (rel, text) in &files {
        let words = [
            p.finding.as_str(),
            p.source.as_str(),
            "Release 2",
            "release changed retention",
            "release cut retention",
            "2.0.1",
            "v2",
            "depends_on",
            "Depends on",
            "finding",
            "Finding",
        ];
        if let Some(word) = first_shown(text, &project, &words) {
            panic!("{rel} shows {word:?}:\n{text}");
        }
    }
}

fn kept(s: &Served, p: &Planted, seed: &Seed) {
    let f = store_block(s, "work", &p.finding);
    assert_eq!(f.block_type, "finding");
    let src = store_block(s, "work", &p.source);
    assert_eq!(src.block_type, "source");
    let claim = store_block(s, "work", &seed.claim);
    assert_eq!(
        claim.links["depends_on"]
            .iter()
            .map(|l| l.target.to_string())
            .collect::<Vec<_>>(),
        vec![p.source.clone()],
        "the store-only link is kept"
    );
}

#[test]
fn rf5_working_copy_never_carries_or_deletes_supporting() {
    let (s, seed, p) = planted();
    ok(&s, &["checkout"]);
    files_clean(&s, &p);
    markdown_clean(&s, &p, "Claims hold.");

    // an entry of either type put in a file by hand is the supporting diagnostic, nested in the
    // commit's E_WC_INVALID; nothing is recorded
    let original = read(&s, "guides/intro.yaml");
    for (ty, id, fields) in [
        (
            "finding",
            "F-QQQQQ",
            "statement: Hand made.\n    evidence:\n    - quote: By hand.\n",
        ),
        (
            "source",
            "S-QQQQQ",
            "title: Release 3\n    kind: release\n    locator: v3\n",
        ),
    ] {
        let text = format!(
            "{original}- id: {id}\n  type: {ty}\n  parent: {}\n  fields:\n    {fields}",
            seed.section
        );
        put(&s, "guides/intro.yaml", &text);
        let want = |d: &Value| {
            d["code"] == "E_WC_SUPPORTING"
                && d["file"] == "guides/intro.yaml"
                && d["message"] == format!("{id} is a {ty}, which lives only in the store")
                && d["fix"]
                    == format!(
                        "record it with rdy_write or rdy new {ty}, then remove the entry from the file"
                    )
        };
        let o = s.rdy(&["--json", "check"]);
        assert!(!o.status.success(), "{ty}: check passed");
        let diags: Value = serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|_| serde_json::from_slice(&o.stderr).unwrap());
        assert!(diags.as_array().unwrap().iter().any(want), "{ty}: {diags}");
        ok(&s, &["add", "guides/intro.yaml"]);
        let (good, v) = json(&s, &["commit", "-m", "by hand"]);
        assert!(!good && v["code"] == E_WC_INVALID, "{ty}: {v}");
        assert!(
            v["diagnostics"].as_array().unwrap().iter().any(want),
            "{ty}: {v}"
        );
        put(&s, "guides/intro.yaml", &original);
        ok(&s, &["add", "guides/intro.yaml"]);
    }
    kept(&s, &p, &seed);

    // a normal commit, with an edit and a deletion, keeps both and the claim's link
    set_body(&s, "guides/intro.yaml", &seed.claim, "Claims still hold.");
    edit(&s, "notes.yaml", |l| {
        l.retain(|e| e["id"].as_str() != Some(seed.note.as_str()))
    });
    ok(&s, &["add", "guides/intro.yaml", "notes.yaml"]);
    ok(&s, &["commit", "-m", "edit and delete"]);
    kept(&s, &p, &seed);
    assert_eq!(
        store_block(&s, "work", &seed.claim).body,
        "Claims still hold."
    );
    files_clean(&s, &p);
    markdown_clean(&s, &p, "Claims still hold.");

    // a change to both made elsewhere comes in by a refresh, which writes neither
    store_write(
        &s,
        "work",
        json!([
            {"op": "update", "id": p.finding, "fields": {"statement": "The release cut retention."}},
            {"op": "update", "id": p.source, "fields": {"version": "2.0.1"}}
        ]),
    );
    let (good, v) = json(&s, &["update"]);
    assert!(good, "{v}");
    files_clean(&s, &p);
    kept(&s, &p, &seed);
    markdown_clean(&s, &p, "Claims still hold.");
}

#[test]
fn r66027_a_project_name_holding_a_forbidden_word_is_not_shown_by_the_page() {
    let (name, words) = ("Rdydv2YexT", ["finding", "v2"]);
    let page = format!("# {name}\n\nClaims hold.\n\n{name}, canon.\n");
    assert_eq!(first_shown(&page, name, &words), None);
    // the same word anywhere else on the page still counts
    let leak = format!("{page}See v2.\n");
    assert_eq!(first_shown(&leak, name, &words), Some("v2"));
}
