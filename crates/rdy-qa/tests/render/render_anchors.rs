//! Block anchors are the site's permalinks: a faster way of reading the words an anchor is made
//! from changes no anchor. Every expected value here was captured before that reader existed.
use rdy_engine::reader::labels::ID_INSIDE;
use rdy_engine::testkit::{
    DENSE_BLOCKS_PER_DOC, DENSE_DECISIONS_PER_ENTITY, DENSE_DOCS, DENSE_ENTITIES, generate_dense,
};
use rdy_engine::{Rdy, Scope};
use rdy_model::{Block, Hash};
use rdy_qa::golden::{self, pages, raw, raw_commit};
use std::path::Path;

/// The ids of the elements of the page `html`, in document order.
fn element_ids(html: &str) -> Vec<&str> {
    html.split(" id=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().expect("a closed attribute"))
        .collect()
}

/// A digest of every element id of every page of the site of `scope`, page by page. Most
/// fixtures draw random block ids, so an element id that holds one reads it as `ID`, and the
/// permalink pages, named by them, are left out.
fn anchors(r: &Rdy, scope: &Scope) -> String {
    let out = tempfile::tempdir().expect("tempdir");
    let site = out.path().join("site");
    rdy_render::render_site(&r.read(), scope, &site).expect("render");
    let mut all = String::new();
    for p in pages(&site) {
        let name = relative(&site, &p);
        if name.starts_with("go/") {
            continue;
        }
        let html = std::fs::read_to_string(&p).expect("read a page");
        let ids = element_ids(&html).join(" ");
        all.push_str(&format!("{name}: {}\n", ID_INSIDE.replace_all(&ids, "ID")));
    }
    Hash::of(all.as_bytes()).to_string()
}

fn relative(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .expect("under the site")
        .components()
        .map(|c| c.as_os_str().to_str().expect("a UTF-8 name").to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// The bodies of the corpus: long first paragraphs, lists, code, links, emphasis, references,
/// escapes and text outside ASCII, each where an anchor's words are read.
const CORPUS: &[&str] = &[
    "A first paragraph that goes on well past six words and well past eighty characters, so that only its opening is read.",
    "Incomprehensibilities characteristically internationalize counterrevolutionaries, institutionalization notwithstanding everything.",
    "supercalifragilisticexpialidocioussupercalifragilisticexpialidocioussupercalifragilisticexpialidocious tail",
    "Short body.",
    "one two three\nfour five\n\nsix seven eight",
    "one\n\n\ntwo\n\n- three\n- four",
    "- first item\n- second item",
    "1. numbered item\n2. another one",
    "Lead in:\n- alpha\n  - beta",
    "A dash - inside a line stays\n-and this is no item\n2026. a year is no item",
    "one two three four five six\n- an item after the sixth word",
    "Use `cargo run --release` to start the thing now",
    "one two three four five six `code after the sixth word`",
    "An unclosed ` backtick stays as written here",
    "```\nfenced code at the top level\n```",
    "~~~ tildes ~~~ are plain text here and more",
    "See [the manual](https://example.org/manual) before you begin the work",
    "one two three four five six [a link](https://example.org)",
    "An [unclosed bracket stays as written in the text",
    "![A remote image](https://example.org/a.png) opens this paragraph",
    "Wow! Such words! They are plain! Really! Truly! Yes!",
    "Some **strong** and *emphasised* words open this body",
    "A lone * star and 2 * 3 stay as written here",
    "one two three four five six*seven* eight",
    "one two three four five six* seven",
    "Refers to {{p-ZZZZZ}} which leads nowhere at all",
    "Refers to {{p-ZZZZZ|its display words}} right at the start",
    "Escaped \\{{braces}} and an escaped \\* star here",
    "A single { brace and a } brace are plain text",
    "Parentheses (like these ones) are plain text in a body",
    "Underscores_stay and <angle brackets> & ampersands too",
    "d-7KQ2M",
    "Naïve café déjà vu: éléphants parlent très fort aujourd'hui",
    "模式匹配是一种强大的控制流结构它允许程序根据值的形状进行分支处理并且同时绑定其中的各个组成部分以便在后续的代码块中直接使用这些名字而不必另行拆解",
    "模式匹配 是 一种 强大 的 控制 流 结构",
    "Emoji 🎉🎊 and combining e\u{301}e\u{301} marks stay whole words",
    "non\u{a0}breaking\u{3000}ideographic\u{2003}em\tand tab spaces",
    "zero\u{200b}width joins these into one word only",
    "line one\r\nline two\r\nline three four five six",
    "\n\n   leading blank lines and indent come first",
    "aaaaaaaaa bbbbbbbbb ccccccccc ddddddddd eeeeeeeee fffffffffffffffffffffffffffff ggg",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbb",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa![x](https://example.org/x.png)",
    "***",
];

/// A view holding one doc with a prose block for each body of [`CORPUS`].
fn corpus() -> (tempfile::TempDir, Rdy) {
    let (d, mut r) = golden::tiny();
    let mut blocks: Vec<Block> = vec![
        raw(
            "d-C0RP5",
            "doc",
            None,
            "a",
            &[
                ("name", "corpus"),
                ("title", "Corpus"),
                ("doc_type", "page"),
            ],
            "",
        ),
        raw(
            "s-C0RP5",
            "section",
            Some("d-C0RP5"),
            "a",
            &[("title", "Bodies")],
            "",
        ),
    ];
    for (n, body) in CORPUS.iter().enumerate() {
        blocks.push(raw(
            &format!("p-C{n:04}"),
            "prose",
            Some("s-C0RP5"),
            &format!("b{n:04}"),
            &[],
            body,
        ));
    }
    raw_commit(&mut r, "corpus", blocks);
    (d, r)
}

/// The ids of the corpus page that are block anchors, in reading order.
const CORPUS_ANCHORS: &[&str] = &[
    "bodies",
    "a-first-paragraph-that-goes-on",
    "incomprehensibilities-characteristically-interna",
    "supercalifragilisticexpialidocioussupercalifragi",
    "short-body",
    "one-two-three-four-five-six",
    "one-two-three-four",
    "first-item-second-item",
    "numbered-item-another-one",
    "lead-in-alpha-beta",
    "a-dash---inside-a-line",
    "one-two-three-four-five-six-2",
    "use-cargo-run---release-to-start",
    "one-two-three-four-five-six-3",
    "an-unclosed-backtick-stays-as",
    "fenced-code-at-the-top-level",
    "tildes-are-plain-text",
    "see-the-manual-before-you-begin",
    "one-two-three-four-five-six-4",
    "an-unclosed-bracket-stays-as-written",
    "a-remote-image-opens-this-paragraph",
    "wow-such-words-they-are-plain",
    "some-strong-and-emphasised-words-open",
    "a-lone-star-and-2",
    "one-two-three-four-five-sixseven",
    "one-two-three-four-five-six-5",
    "refers-to-unresolved-reference-which-leads",
    "refers-to-its-display-words-right",
    "escaped-braces-and-an-escaped",
    "a-single-brace-and-a",
    "parentheses-like-these-ones-are-plain",
    "underscores_stay-and-angle-brackets-ampersands",
    "d-7kq2m",
    "na-ve-caf-d-j-vu-l-phants-parlent",
    "part",
    "part-2",
    "emoji-and-combining-e-e-marks",
    "non-breaking-ideographic-em-and-tab",
    "zero-width-joins-these-into-one-word",
    "line-one-line-two-line-three",
    "leading-blank-lines-and-indent-come",
    "aaaaaaaaa-bbbbbbbbb-ccccccccc-ddddddddd-eeeeeeee",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-2",
    "part-3",
];

#[test]
fn r6608_anchors_equal_the_base_anchors() {
    let mut got: Vec<(&str, String)> = vec![];
    {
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
        got.push(("dense", anchors(&r, &Scope::Canon)));
    }
    {
        let (_d, r, _ids) = golden::project();
        let frozen: Hash = r.read().versions().expect("versions")[0]
            .landing
            .parse()
            .expect("a landing hash");
        got.push(("project canon", anchors(&r, &Scope::Canon)));
        got.push(("project view", anchors(&r, &Scope::View("editing".into()))));
        got.push(("project frozen", anchors(&r, &Scope::At(frozen))));
    }
    got.push(("hostile", anchors(&golden::hostile().1, &Scope::Canon)));
    got.push((
        "generated tree",
        anchors(&golden::generated_tree().1, &Scope::Canon),
    ));
    got.push((
        "retired reference",
        anchors(&golden::retired_reference().1, &Scope::Canon),
    ));
    got.push((
        "decision",
        anchors(&golden::site_with_decision().1, &Scope::Canon),
    ));
    got.push(("tree", anchors(&golden::tree_site().1, &Scope::Canon)));
    got.push((
        "every type",
        anchors(&golden::every_type_site().1, &Scope::Canon),
    ));
    got.push(("decided", anchors(&golden::decided_site().1, &Scope::Canon)));
    got.push((
        "presentational",
        anchors(&golden::presentational_site().1, &Scope::Canon),
    ));
    {
        let (_d, r, _ids) = golden::review_project();
        got.push(("review canon", anchors(&r, &Scope::Canon)));
        got.push((
            "review view",
            anchors(&r, &Scope::View(golden::REVIEW_VIEW.into())),
        ));
    }
    let (_d, r) = corpus();
    let scope = Scope::View("corpus".into());
    got.push(("corpus", anchors(&r, &scope)));
    let out = tempfile::tempdir().expect("tempdir");
    let site = out.path().join("site");
    rdy_render::render_site(&r.read(), &scope, &site).expect("render the corpus");
    let html = golden::html(&site, "corpus.html");
    let main = &html[html.find("<main").expect("a main element")..];
    // the anchors alone: the chrome's `main` and the blocks' own ids stay out
    let ids: Vec<&str> = element_ids(main)
        .into_iter()
        .filter(|i| *i != "main" && !i.starts_with("s-C") && !i.starts_with("p-C"))
        .collect();
    assert_eq!(ids, CORPUS_ANCHORS);
    let want: Vec<(&str, String)> = BASE.iter().map(|(n, d)| (*n, d.to_string())).collect();
    assert_eq!(got, want);
}

/// The digest of every element id of every page of each fixture.
const BASE: &[(&str, &str)] = &[
    (
        "dense",
        "e0e1ef5379cf99fbccc43d77209d82d305e8d73dd3dc060caf81859a79300c21",
    ),
    (
        "project canon",
        "a9d74d5e78c81de9ae87dbf091c938e517f6bd00b1b354c168fbffda40c9a665",
    ),
    (
        "project view",
        "a158633f0a335802c164b849e60710f25a9513f0e8cfc2dd127c654462ce858f",
    ),
    (
        "project frozen",
        "65561c0e0bf2a946cb93fb843a900f973636d49d6bbb29c65e0c4a9db1276aa2",
    ),
    (
        "hostile",
        "c54d3312fdc3889cb71b2d08ac8b67b66f508d8bd3502aa331ffd249a264a448",
    ),
    (
        "generated tree",
        "a9a70d5c14431bfa3f565142d82ad047b005c7fb5663bc24ff0c24f45239ad14",
    ),
    (
        "retired reference",
        "4aac10a39a102f7eb9624e7e827d3c0e10dba08eaea12daf2dbae706b3e74cca",
    ),
    (
        "decision",
        "37f0401d16f0fa37ef502cbe7fa5efb52ece9d19259994014b157d5287d7cc31",
    ),
    (
        "tree",
        "7a32b243d6b4c894b9413ed1e84410b2ff31d2230453233fd872745485a1e4b3",
    ),
    (
        "every type",
        "14c58c4cf4443a112839e4ff4157ec851c324e38e5726d1e1f92219c8fc957e1",
    ),
    (
        "decided",
        "d1260a62dbb0225ddd74c7ba4122883e18d20160bb5e6b0dab596fe5b4d3d931",
    ),
    (
        "presentational",
        "4f1406e08bee48c868e284a4e9547d3a272a4e92e3b1d907a61ab50e7d90be95",
    ),
    (
        "review canon",
        "d866ffd35ba01fd599e1b0a42249cd59098e0ed9addef52c535a0ae82fbf05bc",
    ),
    (
        "review view",
        "e27a3a32d25b187ef4d965a0f77c353cf69f66dbec0a4da7acabbd6f7a97aeef",
    ),
    (
        "corpus",
        "f9589d4dfd71d2545fbb87e6074c29b12d3f465eddfe4ace56d258fb75c283e5",
    ),
];
