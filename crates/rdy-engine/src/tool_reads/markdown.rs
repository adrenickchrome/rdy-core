//! `rdy_read` markdown (md1): every block's primary content and its id. Folders are path
//! headings; section headings count from their doc (doc `#`, its sections `##`).
//!
//! End marks (D-1JVRB) say where a block, a section and a doc end wherever Markdown alone would
//! lose it. Each is a line of its own, `` `/<id>` ``, after a blank line; a doc's is
//! `` `/<id>@<digest>` `` ([`doc_digest`]). A block that the budget cut ends with `` `!<id>` ``.
use crate::markdown_import::maps_to_one_block;
use crate::{Materialized, field_json};
use rdy_model::{Block, BlockId, FieldValue, Hash, decision, tree};
use rdy_schema::{Pack, TypeClass};

/// How far below its doc `b` sits (the doc itself is 0), or None outside a doc.
pub fn doc_depth(m: &Materialized, b: &Block) -> Option<usize> {
    let mut cur = b;
    for depth in 0..=m.len() {
        if cur.block_type == tree::DOC {
            return Some(depth);
        }
        if cur.block_type == tree::FOLDER {
            return None;
        }
        cur = m.get(cur.parent.as_ref()?)?;
    }
    None
}

/// A list item or cell as the read shows it.
pub(crate) fn text(v: &FieldValue) -> String {
    match v {
        FieldValue::Str(s) => s.clone(),
        other => field_json(other).to_string(),
    }
}

pub(crate) fn list(b: &Block, name: &str) -> Vec<String> {
    match b.fields.get(name) {
        Some(FieldValue::List(items)) => items.iter().map(text).collect(),
        _ => vec![],
    }
}

pub(crate) fn cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// One table line of `cells`, each already a [`cell`].
pub(crate) fn row_line(cells: &[String]) -> String {
    format!("| {} |", cells.join(" | "))
}

/// Figure alt text safe inside `![..]`: backslash, `[` and `]` escaped, line breaks as spaces.
pub(crate) fn alt_text(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace(['\n', '\r'], " ")
}

/// A fenced code block whose fence is longer than any backtick run in `body` (at least 3).
fn fenced(lang: &str, body: &str) -> String {
    let (mut longest, mut run) = (0, 0);
    for c in body.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let lang = shown_lang(lang);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{lang}\n{body}\n{fence}")
}

/// The info string of a fence for `lang`: no backticks, ends at the first whitespace.
pub(crate) fn shown_lang(lang: &str) -> String {
    lang.chars()
        .filter(|c| *c != '`')
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| !c.is_whitespace())
        .collect()
}

/// The heading level of a section `depth` below its doc.
fn heading_level(depth: Option<usize>) -> usize {
    (depth.unwrap_or(1) + 1).min(6)
}

fn end_mark(target: &str) -> String {
    format!("\n\n`/{target}`")
}

/// The mark that ends a block the budget cut.
pub fn cut_mark(id: &str) -> String {
    format!("`!{id}`")
}

/// The digest in a doc end mark: the id and version of `doc` and of each content block under it,
/// in reading order. A block that `pack` classes as supporting is not content, so a decision or a
/// question that is added, edited or moved leaves the digest as it is.
pub fn doc_digest(m: &Materialized, pack: &Pack, doc: &Block) -> String {
    let mut bytes = b"rdy-doc-read-1\0".to_vec();
    let mut stack = vec![doc];
    while let Some(b) = stack.pop() {
        if pack.class_of(&b.block_type) != TypeClass::Supporting {
            let version = m.version_of(&b.id).unwrap_or_else(|| b.version_hash());
            bytes.extend(format!("{} {version}\n", b.id).into_bytes());
        }
        stack.extend(m.children(Some(&b.id)).into_iter().rev());
    }
    Hash::of(&bytes).to_string()[..12].to_string()
}

/// The doc end mark that follows `b` when it is the last block of its doc: `next`, the block
/// after it in the read, is none or outside that doc. The caller knows the read holds the doc.
pub fn doc_end_mark(
    m: &Materialized,
    pack: &Pack,
    b: &Block,
    next: Option<&Block>,
) -> Option<String> {
    let doc = m.doc_of(&b.id)?;
    let more = next
        .and_then(|n| m.doc_of(&n.id))
        .is_some_and(|d| d.id == doc.id);
    (!more).then(|| end_mark(&format!("{}@{}", doc.id, doc_digest(m, pack, doc))))
}

/// `md` without the anchor of block `id`: the block's shown text.
fn shown_text(md: &str, id: &BlockId) -> String {
    match md.split_once(&format!("`{id}`")) {
        Some((head, tail)) => format!("{head}{}", tail.strip_prefix(' ').unwrap_or(tail)),
        None => md.to_string(),
    }
}

/// The block and section end marks that follow `b`, whose markdown is `md`; `next` is the block
/// after it in the read.
///
/// - A content block has its mark when the import mapping reads its shown text as anything other
///   than one block ([`maps_to_one_block`]).
/// - A section that ends before `next`, in the same doc, has its mark, inner sections first,
///   unless `next` is a section that its heading level already places.
pub fn end_marks(m: &Materialized, b: &Block, md: &str, next: Option<&Block>) -> String {
    let mut out = String::new();
    let container = [tree::FOLDER, tree::DOC, "section"].contains(&b.block_type.as_str());
    if !container && !maps_to_one_block(&shown_text(md, &b.id)) {
        out.push_str(&end_mark(b.id.as_str()));
    }
    let doc_of = |x: &Block| m.doc_of(&x.id).map(|d| d.id.clone());
    let Some(next) = next.filter(|n| doc_of(n) == doc_of(b)) else {
        return out;
    };
    let parent_of = |x: &Block| x.parent.as_ref().and_then(|p| m.get(p));
    // the sections that hold `b`, or are `b`, and do not hold `next`
    let mut ended = vec![];
    let mut cur = Some(b);
    for _ in 0..=m.len() {
        let Some(c) = cur.filter(|c| next.parent.as_ref() != Some(&c.id)) else {
            break;
        };
        if c.block_type == "section" {
            ended.push(c);
        }
        cur = parent_of(c);
    }
    // a heading closes every section at its level or deeper, and no other
    let level = |x: &Block| heading_level(doc_depth(m, x));
    let placed = next.block_type == "section" && {
        let at = level(next);
        ended.iter().all(|s| level(s) >= at)
            && parent_of(next).is_none_or(|p| p.block_type != "section" || level(p) < at)
    };
    if !placed {
        out.extend(ended.iter().map(|s| end_mark(s.id.as_str())));
    }
    out
}

/// One block as markdown. `depth` is its depth below its doc ([`doc_depth`]); `status` is a
/// decision's derived status.
pub fn block_markdown(
    b: &Block,
    m: &Materialized,
    depth: Option<usize>,
    status: Option<&str>,
) -> String {
    let f = |name: &str| b.field_str(name).unwrap_or("").to_string();
    let id = b.id.to_string();
    let with_body = |head: String| {
        if b.body.is_empty() {
            head
        } else {
            format!("{head}\n\n{}", b.body)
        }
    };
    match b.block_type.as_str() {
        t if t == tree::FOLDER => {
            let path = m.path_of(&b.id).unwrap_or_else(|| f("name"));
            format!("# {path}/ {{#{id}}}")
        }
        t if t == tree::DOC => format!("# {} {{#{id}}}", f("title")),
        "section" => with_body(format!(
            "{} {} {{#{id}}}",
            "#".repeat(heading_level(depth)),
            f("title")
        )),
        "term" | "component" | "actor" | "interface" => {
            format!("`{id}` **{}** — {}", f("name"), b.body)
        }
        t if t == decision::DECISION => {
            let stored = f("status");
            let mut out = vec![format!(
                "> `{id}` decision [{}]: {}",
                status.unwrap_or(&stored),
                f("statement")
            )];
            out.extend(list(b, "options").into_iter().map(|o| format!("> - {o}")));
            if !b.body.is_empty() {
                out.push(">".into());
                out.extend(b.body.lines().map(|l| format!("> {l}")));
            }
            out.join("\n")
        }
        t if t == decision::QUESTION => with_body(format!("`{id}` **Question:** {}", f("prompt"))),
        "flow" => {
            let steps: Vec<String> = list(b, "steps")
                .iter()
                .enumerate()
                .map(|(i, s)| format!("{}. {s}", i + 1))
                .collect();
            with_body(format!(
                "`{id}` **Flow: {}**\n\n{}",
                f("name"),
                steps.join("\n")
            ))
        }
        "figure" => format!(
            "`{id}` ![{}](rdy-blob:{}) ({})",
            alt_text(&f("alt")),
            f("blob"),
            f("media_type")
        ),
        "diagram" => format!("`{id}` {}\n\n{}", f("alt"), fenced(&f("lang"), &b.body)),
        "code" => format!("`{id}`\n\n{}", fenced(&f("lang"), &b.body)),
        "table" => {
            let cols = list(b, "columns");
            let mut out = vec![format!("`{id}`"), String::new()];
            out.push(row_line(&cols.iter().map(|c| cell(c)).collect::<Vec<_>>()));
            out.push(format!("|{}", " --- |".repeat(cols.len().max(1))));
            if let Some(FieldValue::List(rows)) = b.fields.get("rows") {
                for row in rows {
                    let cells: Vec<String> = match row {
                        FieldValue::List(cs) => cs.iter().map(|v| cell(&text(v))).collect(),
                        other => vec![cell(&text(other))],
                    };
                    out.push(row_line(&cells));
                }
            }
            out.join("\n")
        }
        _ => format!("`{id}` {}", b.body),
    }
}
