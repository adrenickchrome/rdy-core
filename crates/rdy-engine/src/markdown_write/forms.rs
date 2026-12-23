//! The read's forms ([`crate::tool_reads::markdown::block_markdown`]) and their inverses: how
//! far an anchored block's text goes, and what it changes of the stored block. A field is
//! compared as the read shows it, and written only when its shown text changed.
use super::Changes;
use super::walk::skip_blank;
use crate::error::RdyError;
use crate::markdown_import::{BlockKind, first_block};
use crate::tool_reads::markdown::{alt_text, cell, list, row_line, shown_lang, text};
use rdy_model::{Block, FieldValue};

/// The form the read gives a content block.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    /// `**name** — body`.
    Named,
    Flow,
    Figure,
    Diagram,
    Code,
    Table,
    /// The body alone.
    Plain,
}

impl Form {
    pub(super) fn of(block_type: &str) -> Form {
        match block_type {
            "term" | "component" | "actor" | "interface" => Form::Named,
            "flow" => Form::Flow,
            "figure" => Form::Figure,
            "diagram" => Form::Diagram,
            "code" => Form::Code,
            "table" => Form::Table,
            _ => Form::Plain,
        }
    }
}

/// `s` without its leading blank lines and its trailing whitespace.
pub(super) fn trimmed_body(s: &str) -> &str {
    let lead = s.len() - s.trim_start().len();
    let line = s[..lead].rfind('\n').map_or(0, |i| i + 1);
    s[line..].trim_end()
}

/// Where the text of an anchored block with no end mark ends, in `rest`, the text after its
/// anchor. It is the first block of that text, as the read's end mark rule counts it. When the
/// anchor stands alone on its line, the block after it is the block's text, unless that block
/// is a heading, or `marks` says it has an anchor or a mark of its own. A block that starts as
/// the stored body `own` does is the block's text whatever it starts with: the read puts the
/// anchor alone before a body that starts with blank lines.
pub(super) fn extent(
    form: Form,
    rest: &str,
    own: &str,
    marks: impl Fn(&str) -> bool,
) -> Result<usize, RdyError> {
    let line_end = rest.find('\n').unwrap_or(rest.len());
    let start = if !rest[..line_end].trim().is_empty() {
        usize::from(rest.starts_with(' '))
    } else {
        let next = (line_end + 1).min(rest.len());
        let follows = rest[next..].split('\n').next().unwrap_or("");
        if !follows.trim().is_empty() {
            next
        } else {
            let at = skip_blank(rest, next);
            let line = rest[at..].split('\n').next().unwrap_or("");
            if at >= rest.len() {
                return Ok(line_end);
            }
            let first_own = trimmed_body(own).split('\n').next().unwrap_or("");
            if first_own.is_empty() || line.trim_end() != first_own.trim_end() {
                let heading = first_block(&rest[at..])?
                    .is_some_and(|b| matches!(b.kind, BlockKind::Heading { .. }));
                if heading || marks(line) {
                    return Ok(line_end);
                }
            }
            at
        }
    };
    let Some(first) = first_block(&rest[start..])? else {
        return Ok(line_end);
    };
    let end = start + first.end;
    // a diagram's alt text and a flow's name stand before their fence and list
    let second = match (form, &first.kind) {
        (Form::Diagram, BlockKind::Code) => None,
        (Form::Diagram, _) | (Form::Flow, _) => first_block(&rest[end..])?.filter(|b| {
            matches!(
                (form, &b.kind),
                (Form::Diagram, BlockKind::Code) | (Form::Flow, BlockKind::OrderedList)
            )
        }),
        _ => None,
    };
    Ok(second.map_or(end, |b| end + b.end))
}

/// What `rest`, the text after the anchor of `b`, changes; `None` when it does not have the
/// form of `b`'s type.
pub(super) fn changes(b: &Block, rest: &str) -> Option<Changes> {
    let sent = trimmed_body(rest.strip_prefix(' ').unwrap_or(rest));
    let mut out = Changes::default();
    match Form::of(&b.block_type) {
        Form::Plain => body(&mut out, b, sent),
        Form::Named => {
            let (name, after) = sent.strip_prefix("**")?.split_once("** —")?;
            if !(after.is_empty() || after.starts_with([' ', '\n'])) {
                return None;
            }
            field(&mut out, b, "name", name);
            let after = after.strip_prefix(' ').unwrap_or(after);
            body(&mut out, b, trimmed_body(after));
        }
        Form::Flow => flow(&mut out, b, sent)?,
        Form::Figure => figure(&mut out, b, sent)?,
        Form::Code => {
            let (before, lang, code) = fence(sent)?;
            if !before.is_empty() {
                return None;
            }
            language(&mut out, b, &lang);
            if code != b.body {
                out.body = Some(code);
            }
        }
        Form::Diagram => {
            let (alt, lang, source) = fence(sent)?;
            let alt = alt.trim();
            if alt != b.field_str("alt").unwrap_or("").trim() {
                if alt.is_empty() {
                    out.unset.push("alt".into());
                } else {
                    out.set.insert("alt".into(), FieldValue::Str(alt.into()));
                }
            }
            language(&mut out, b, &lang);
            if source != b.body {
                out.body = Some(source);
            }
        }
        Form::Table => table(&mut out, b, sent)?,
    }
    Some(out)
}

/// Sets the string field `name` when `sent` differs from it.
fn field(out: &mut Changes, b: &Block, name: &str, sent: &str) {
    if sent.trim() != b.field_str(name).unwrap_or("").trim() {
        out.set
            .insert(name.into(), FieldValue::Str(sent.trim().into()));
    }
}

fn body(out: &mut Changes, b: &Block, sent: &str) {
    if sent != trimmed_body(&b.body) {
        out.body = Some(sent.to_string());
    }
}

fn language(out: &mut Changes, b: &Block, sent: &str) {
    if sent == shown_lang(b.field_str("lang").unwrap_or("")) {
        return;
    }
    if sent.is_empty() {
        out.unset.push("lang".into());
    } else {
        out.set.insert("lang".into(), FieldValue::Str(sent.into()));
    }
}

/// The number of an ordered list item's marker line and its text, after `N. ` or `N) `.
fn step(line: &str) -> Option<(u32, &str)> {
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if !(1..=9).contains(&digits) {
        return None;
    }
    let rest = line[digits..].strip_prefix(['.', ')'])?;
    let item = if rest.is_empty() {
        rest
    } else {
        rest.strip_prefix(' ')?
    };
    Some((line[..digits].parse().ok()?, item))
}

/// `**Flow: name**`, its numbered steps (a line with no number goes on the step above it) and,
/// after a blank line, its body.
fn flow(out: &mut Changes, b: &Block, sent: &str) -> Option<()> {
    let lines: Vec<&str> = sent.split('\n').collect();
    let blank = |i: usize| lines[i].trim().is_empty();
    let head_end = (0..lines.len()).find(|&i| blank(i)).unwrap_or(lines.len());
    let head = lines[..head_end].join("\n");
    let name = head
        .trim_end()
        .strip_prefix("**Flow: ")?
        .strip_suffix("**")?;
    field(out, b, "name", name);
    // the first line at or after `i` that is not blank
    let filled = |i: usize| (i..lines.len()).find(|&i| !blank(i)).unwrap_or(lines.len());
    let mut steps: Vec<String> = vec![];
    let mut number = 0;
    let mut at = filled(head_end);
    while at < lines.len() {
        if let Some((n, s)) = step(lines[at]) {
            number = n;
            steps.push(s.to_string());
            at += 1;
        } else if blank(at) {
            // a loose list goes on; a list that starts again at 1, or anything else, is the body
            let next = filled(at);
            let goes_on = lines
                .get(next)
                .and_then(|l| step(l))
                .is_some_and(|(n, _)| !steps.is_empty() && !(n == 1 && number > 1));
            if !goes_on {
                break;
            }
            at = next;
        } else if let Some(last) = steps.last_mut() {
            last.push('\n');
            last.push_str(lines[at]);
            at += 1;
        } else {
            break;
        }
    }
    let stored = match b.fields.get("steps") {
        Some(FieldValue::List(items)) => items.as_slice(),
        _ => &[],
    };
    let same = |i: usize, s: &str| {
        stored
            .get(i)
            .is_some_and(|v| text(v).trim_end() == s.trim_end())
    };
    if steps.len() != stored.len() || !steps.iter().enumerate().all(|(i, s)| same(i, s)) {
        let steps = steps
            .iter()
            .enumerate()
            .map(|(i, s)| match same(i, s) {
                true => stored[i].clone(),
                false => FieldValue::Str(s.trim_end().to_string()),
            })
            .collect();
        out.set.insert("steps".into(), FieldValue::List(steps));
    }
    body(out, b, trimmed_body(&lines[filled(at)..].join("\n")));
    Some(())
}

/// Figure alt text as [`alt_text`] escaped it, without the escapes.
fn unescape_alt(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(&next @ ('\\' | '[' | ']')) if c == '\\' => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// `![alt](rdy-blob:hash) (media type)`.
fn figure(out: &mut Changes, b: &Block, sent: &str) -> Option<()> {
    let inner = sent.strip_prefix("![")?;
    let bytes = inner.as_bytes();
    let mut close = 0;
    while close < bytes.len() && bytes[close] != b']' {
        close += if bytes[close] == b'\\' { 2 } else { 1 };
    }
    let rest = inner.get(close..)?.strip_prefix("](rdy-blob:")?;
    let alt = inner[..close].replace('\n', " ");
    let (blob, rest) = rest.split_once(')')?;
    let media = rest.strip_prefix(" (")?.strip_suffix(')')?;
    if alt != alt_text(b.field_str("alt").unwrap_or("")) {
        out.set
            .insert("alt".into(), FieldValue::Str(unescape_alt(&alt)));
    }
    field(out, b, "blob", blob);
    field(out, b, "media_type", media);
    Some(())
}

/// The fence that a line opens or closes: its indent, character, length and what follows it.
fn fence_line(line: &str) -> Option<(usize, char, usize, &str)> {
    let t = line.trim_start_matches(' ');
    let indent = line.len() - t.len();
    let c = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let rest = t.trim_start_matches(c);
    let len = t.len() - rest.len();
    (indent <= 3 && len >= 3 && !(c == '`' && rest.contains('`'))).then_some((indent, c, len, rest))
}

/// The text before the fenced block that ends `sent`, the block's language and its body.
fn fence(sent: &str) -> Option<(String, String, String)> {
    let lines: Vec<&str> = sent.split('\n').collect();
    let mut at = 0;
    while at < lines.len() {
        let Some((indent, c, len, info)) = fence_line(lines[at]) else {
            at += 1;
            continue;
        };
        let end = (at + 1..lines.len()).find(|&i| {
            fence_line(lines[i])
                .is_some_and(|(_, d, n, rest)| d == c && n >= len && rest.trim().is_empty())
        })?;
        if end + 1 < lines.len() {
            at = end + 1;
            continue;
        }
        let body: Vec<&str> = lines[at + 1..end]
            .iter()
            .map(|l| {
                let spaces = l.len() - l.trim_start_matches(' ').len();
                &l[spaces.min(indent)..]
            })
            .collect();
        let lang = info.split_whitespace().next().unwrap_or("");
        let before = lines[..at].join("\n").trim_end().to_string();
        return Some((before, lang.to_string(), body.join("\n")));
    }
    None
}

/// The cells of one table line; `\|` is a pipe.
fn cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let mut out = vec![];
    let mut cur = String::new();
    for c in t.strip_prefix('|').unwrap_or(t).chars() {
        match c {
            '|' if cur.ends_with('\\') => {
                cur.pop();
                cur.push('|');
            }
            '|' => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    if !cur.trim().is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// The cells of a sent line: a cell that shows what the stored cell in its place shows keeps
/// the stored value.
fn merged(line: &str, stored: &[FieldValue]) -> Vec<FieldValue> {
    cells(line)
        .iter()
        .enumerate()
        .map(|(i, sent)| match stored.get(i) {
            Some(v) if text(v).replace('\n', " ").trim() == sent.trim() => v.clone(),
            _ => FieldValue::Str(sent.trim().to_string()),
        })
        .collect()
}

/// The header line, the delimiter line and one line for each row.
fn table(out: &mut Changes, b: &Block, sent: &str) -> Option<()> {
    let lines: Vec<&str> = sent.split('\n').collect();
    let [header, delimiter, rows @ ..] = lines.as_slice() else {
        return None;
    };
    let is_rule = |c: &String| {
        let c = c.trim();
        let c = c.strip_prefix(':').unwrap_or(c);
        let c = c.strip_suffix(':').unwrap_or(c);
        !c.is_empty() && c.bytes().all(|b| b == b'-')
    };
    if !delimiter.contains('|') || !cells(delimiter).iter().all(is_rule) {
        return None;
    }
    if rows.iter().any(|r| r.trim().is_empty()) {
        return None;
    }
    let columns: Vec<String> = list(b, "columns").iter().map(|c| cell(c)).collect();
    if header.trim() != row_line(&columns).trim() {
        let stored = match b.fields.get("columns") {
            Some(FieldValue::List(items)) => items.as_slice(),
            _ => &[],
        };
        let new = merged(header, stored);
        if new != stored {
            out.set.insert("columns".into(), FieldValue::List(new));
        }
    }
    let stored = match b.fields.get("rows") {
        Some(FieldValue::List(items)) => items.as_slice(),
        _ => &[],
    };
    let row_cells = |row: &FieldValue| match row {
        FieldValue::List(cs) => cs.clone(),
        other => vec![other.clone()],
    };
    let shown: Vec<String> = stored
        .iter()
        .map(|r| {
            row_line(
                &row_cells(r)
                    .iter()
                    .map(|v| cell(&text(v)))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let same = |sent: &str, i: usize| sent.trim() == shown[i].trim();
    // the unchanged rows at the top and at the bottom keep their values when rows between
    // them are added or removed; the rows between are compared place by place
    let most = rows.len().min(stored.len());
    let top = (0..most).take_while(|&i| same(rows[i], i)).count();
    let bottom = (0..most - top)
        .take_while(|&i| same(rows[rows.len() - 1 - i], stored.len() - 1 - i))
        .count();
    let new: Vec<FieldValue> = rows
        .iter()
        .enumerate()
        .map(|(i, line)| {
            if i < top {
                stored[i].clone()
            } else if i >= rows.len() - bottom {
                stored[stored.len() - (rows.len() - i)].clone()
            } else {
                let old = stored[..stored.len() - bottom].get(i);
                match old {
                    Some(old) if same(line, i) => old.clone(),
                    Some(old) => FieldValue::List(merged(line, &row_cells(old))),
                    None => FieldValue::List(merged(line, &[])),
                }
            }
        })
        .collect();
    if new != stored {
        out.set.insert("rows".into(), FieldValue::List(new));
    }
    Some(())
}
