//! `llms.txt`: the site's contents for an outside agent, in exactly the words a reader sees (FW-D5
//! refined). No id, type, status, hash or JSON appears here.
//!
//! `llms-full.txt` beside it holds every folder's and doc's own text, in reading order, each
//! page's title a `#` heading: the words its page shows, and nothing a reader can't see.
use crate::page::PageContext;
use crate::site::Site;
use crate::version;
use std::borrow::Cow;
use std::ops::Range;

/// The most characters of a page's first prose that `llms.txt` shows beside its link.
const BLURB_MAX: usize = 160;

/// A text as one line: runs of whitespace become one space.
pub(crate) fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The five entities `escape` writes, decoded (`&amp;` last, so `&amp;lt;` stays `&lt;`).
pub(crate) fn decode(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// The elements that part words: every other tag (a link, `<code>`, `<strong>`) sits inside a
/// line of text, so `<code>go north</code>;` reads `go north;`.
const BLOCK: [&str; 30] = [
    "p",
    "div",
    "br",
    "hr",
    "li",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "table",
    "thead",
    "tbody",
    "tr",
    "td",
    "th",
    "caption",
    "figure",
    "figcaption",
    "pre",
    "blockquote",
    "aside",
    "details",
    "summary",
];

/// The text of a piece of the renderer's own HTML (the escaped text `text_html` writes): tags
/// dropped (a block-level one parts the words around it), the five entities `escape` writes
/// decoded.
fn plain(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut tag: Option<String> = None;
    for c in html.chars() {
        match (&mut tag, c) {
            // `escape` turns every `<` of the author's text into `&lt;`, so a bare one opens a tag
            (None, '<') => tag = Some(String::new()),
            (Some(t), '>') => {
                let name = t
                    .trim_start_matches('/')
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if BLOCK.contains(&name.as_str()) {
                    text.push(' ');
                }
                tag = None;
            }
            (Some(t), c) => t.push(c),
            (None, c) => text.push(c),
        }
    }
    one_line(&decode(&text))
}

/// `s` as Markdown text: every character that could start markup is backslash-escaped, so the
/// words read as they are written and never become a link, code, emphasis or a heading.
fn md_text(s: &str) -> String {
    md_escape(s, true)
}

/// [`md_text`]; `line_start` says whether `s` begins a line, where a `#`, `-`, `+` or `N.` would
/// open a heading, a list item or a numbered one.
pub(crate) fn md_escape(s: &str, line_start: bool) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let lead = s.len() - s.trim_start().len();
    out.push_str(&s[..lead]);
    let body = &s[lead..];
    if line_start {
        let digits = body.bytes().take_while(u8::is_ascii_digit).count();
        match body.chars().next() {
            Some(c @ ('#' | '-' | '+')) => {
                out.push('\\');
                out.push(c);
                return out + &md_chars(&body[1..]);
            }
            Some(_) if digits > 0 && body[digits..].starts_with(['.', ')']) => {
                out.push_str(&body[..digits]);
                out.push('\\');
                return out + &md_chars(&body[digits..]);
            }
            _ => {}
        }
    }
    out + &md_chars(body)
}

/// `s` with each of `\ ` * _ [ ] < > !` backslash-escaped.
fn md_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '!') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A title as link text: nothing in it can close the link or start a destination.
fn link_text(title: &str) -> String {
    let spaced: String = title
        .chars()
        .map(|c| match c {
            '[' | ']' | '(' | ')' | '\n' | '\r' => ' ',
            c => c,
        })
        .collect();
    spaced.trim().to_string()
}

/// What a page is about, in a line: a folder's description, a doc's first prose.
fn blurb(p: &PageContext, site: &Site) -> Option<String> {
    let text = match p.kind {
        "folder" => site.description_words(p.body.folder.as_ref()?.description.as_deref()?),
        "doc" => {
            // the doc's first prose is its lede when it opens the doc, else the first prose block
            let html = p.body.doc.as_ref()?.lede.as_deref().or_else(|| {
                p.items
                    .iter()
                    .find(|i| i.block_type == "prose")
                    .map(|i| i.html.as_str())
            })?;
            plain(html)
        }
        _ => return None,
    };
    let cut: String = text.chars().take(BLURB_MAX).collect();
    let cut = cut.trim_end();
    (!cut.is_empty()).then(|| md_text(cut))
}

/// What both files open with, as the home page shows it: the site's name, its description when
/// the project has one, and the colophon every page's footer carries. The range is where the
/// label's text went; a named profile with no chosen tag has no label, so its colophon is the
/// name alone and the range is empty. A live profile's label is its whole colophon sentence,
/// written as it is, all of it in the range.
fn head(
    site_name: &str,
    description: Option<&str>,
    version: &version::Label,
) -> (String, Range<usize>) {
    let name = one_line(site_name);
    let mut t = format!("# {name}\n\n");
    if let Some(d) = description.map(one_line).filter(|d| !d.is_empty()) {
        t.push_str(&format!("> {d}\n\n"));
    }
    // a live profile's label is the whole sentence, its period included (D-CWC91)
    if version.complete_colophon {
        let start = t.len();
        t.push_str(&one_line(&version.text));
        let at = start..t.len();
        t.push_str("\n\n");
        return (t, at);
    }
    if version.text.is_empty() {
        t.push_str(&format!("{name}.\n\n"));
        let at = t.len()..t.len();
        return (t, at);
    }
    if version.frozen {
        t.push_str(&format!("A snapshot of {name} at "));
    } else {
        t.push_str(&format!("{name}, "));
    }
    let start = t.len();
    t.push_str(&one_line(&version.text));
    let at = start..t.len();
    t.push_str(".\n\n");
    (t, at)
}

/// A file's text would take more bytes than it may: how many its buffer held when it stopped.
#[derive(Debug)]
pub(crate) struct Over {
    pub held: usize,
}

/// A file's text as it is written, held to `cap` bytes: a piece that would take it over is
/// refused before the text holds it, and the buffer never grows past the cap.
struct Capped {
    s: String,
    cap: usize,
}

impl Capped {
    fn new(cap: usize) -> Capped {
        Capped {
            s: String::new(),
            cap,
        }
    }

    fn push_str(&mut self, x: &str) -> Result<(), Over> {
        let end = self
            .s
            .len()
            .checked_add(x.len())
            .filter(|end| *end <= self.cap)
            .ok_or(Over {
                held: self.s.capacity(),
            })?;
        if end > self.s.capacity() {
            let grown = self.s.capacity().saturating_mul(2).max(end).min(self.cap);
            self.s.reserve_exact(grown - self.s.len());
        }
        self.s.push_str(x);
        Ok(())
    }
}

/// [`Capped`] text that never ends in whitespace: what a piece ends with is held back until
/// words follow it, so the text is the pieces' `trim_end` as it is written.
struct Trimmed {
    t: Capped,
    tail: String,
}

impl Trimmed {
    fn push_str(&mut self, x: &str) -> Result<(), Over> {
        let words = x.trim_end();
        if !words.is_empty() {
            self.t.push_str(&self.tail)?;
            self.tail.clear();
            self.t.push_str(words)?;
        }
        self.tail.push_str(&x[words.len()..]);
        Ok(())
    }
}

/// The text of `llms.txt`, at most `cap` bytes: `pages` are in tree order.
fn index_text(
    site: &Site,
    pages: &[PageContext],
    site_name: &str,
    description: Option<&str>,
    version: &version::Label,
    cap: usize,
) -> Result<(String, Range<usize>), Over> {
    let (head, at) = head(site_name, description, version);
    let mut t = Capped::new(cap);
    t.push_str(&head)?;
    t.push_str("## Pages\n\n")?;
    for p in pages.iter().filter(|p| matches!(p.kind, "doc" | "folder")) {
        // a folder's page is `<folder>/index.html`, one level above the pages it holds
        let depth = p.page_url.matches('/').count() - usize::from(p.kind == "folder");
        t.push_str(&"  ".repeat(depth))?;
        t.push_str(&format!(
            "- [{}]({})",
            link_text(&one_line(&p.title)),
            p.page_url
        ))?;
        if let Some(b) = blurb(p, site) {
            t.push_str(": ")?;
            t.push_str(&b)?;
        }
        t.push_str("\n")?;
    }
    let reference: Vec<String> = pages
        .iter()
        .filter_map(|p| match p.kind {
            "glossary" => Some(format!("- [Glossary]({})\n", p.page_url)),
            "questions" => Some(format!("- [Open questions]({})\n", p.page_url)),
            "disagreements" => Some(format!("- [Where the docs disagree]({})\n", p.page_url)),
            _ => None,
        })
        .collect();
    if !reference.is_empty() {
        t.push_str("\n## Reference\n\n")?;
        for r in &reference {
            t.push_str(r)?;
        }
    }
    Ok((t.s, at))
}

/// How a line of [`reader_text`] joins the one before it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Paragraph,
    /// A list item: consecutive ones are not parted by a blank line.
    Item,
    /// A table row: likewise.
    Row,
    /// A fenced block of preformatted text.
    Fence,
}

/// The lines [`reader_text`] builds.
#[derive(Default)]
struct Lines {
    done: Vec<(Line, String)>,
    /// The text of the line being built, its whitespace collapsed when it ends.
    cur: String,
    /// What the line being built starts with (a heading's `#`s, a list item's marker).
    prefix: String,
    kind: Option<Line>,
    /// The open lists: a counter for a numbered one.
    lists: Vec<Option<usize>>,
    /// The cells of the table row being built.
    cells: usize,
}

impl Lines {
    /// Ends the line being built; a line with no words is dropped.
    fn flush(&mut self) {
        let words = one_line(&self.cur);
        self.cur.clear();
        if words.is_empty() {
            return;
        }
        let kind = self.kind.take().unwrap_or(Line::Paragraph);
        let line = std::mem::take(&mut self.prefix) + &words;
        self.done.push((kind, line));
    }

    /// Ends the line being built, and what it started with even when it had no words: an empty
    /// list item or heading does not lend its marker to the next line.
    fn end(&mut self) {
        self.flush();
        self.kind = None;
        self.prefix.clear();
    }

    /// Starts a line of `kind` that begins with `prefix`.
    fn start(&mut self, kind: Line, prefix: String) {
        self.flush();
        self.kind = Some(kind);
        self.prefix = prefix;
    }

    /// The lines, a blank line between two that are not items of one list or rows of one table.
    fn text(&self) -> String {
        let mut out = String::new();
        let mut last: Option<Line> = None;
        for (kind, line) in &self.done {
            if let Some(l) = last {
                let tight = l == *kind && matches!(kind, Line::Item | Line::Row);
                out.push_str(if tight { "\n" } else { "\n\n" });
            }
            out.push_str(line);
            last = Some(*kind);
        }
        out
    }
}

/// The value of attribute `key` in a start tag's text (its name, then its attributes), as written:
/// quoted values may hold spaces and `=`, so a title or href that mentions an attribute is not one.
pub(crate) fn attr<'a>(tag: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = tag.trim_start_matches(|c: char| !c.is_whitespace());
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        rest = rest[end..].trim_start();
        let value = match rest.strip_prefix('=') {
            Some(v) => {
                let v = v.trim_start();
                let (value, after) = match v.chars().next() {
                    Some(q @ ('"' | '\'')) => {
                        let body = &v[1..];
                        let close = body.find(q).unwrap_or(body.len());
                        (&body[..close], body.get(close + 1..).unwrap_or_default())
                    }
                    _ => {
                        let close = v.find(char::is_whitespace).unwrap_or(v.len());
                        (&v[..close], &v[close..])
                    }
                };
                rest = after;
                value
            }
            None => "",
        };
        if name.eq_ignore_ascii_case(key) {
            return Some(value);
        }
    }
}

/// An element whose words a reader never sees on the page: a reader control (a button's label or
/// a diagram's open link, `p class="diagram-open"`; D-3BM8P), what only a screen reader hears
/// (`class="visually-hidden"`), the diagram canvas (`aria-hidden="true"`; its words are under
/// "Diagram source"), and a script, a stylesheet (an SVG's own included) or a template. Only the
/// attributes count, never an href or title that mentions them.
pub(crate) fn unseen(name: &str, tag: &str) -> bool {
    matches!(name, "button" | "script" | "style" | "template")
        || (name == "p" && attr(tag, "class") == Some("diagram-open"))
        || attr(tag, "aria-hidden") == Some("true")
        || attr(tag, "class").is_some_and(|c| c.split_whitespace().any(|c| c == "visually-hidden"))
}

/// The elements that have no closing tag.
const VOID: [&str; 6] = ["br", "img", "hr", "input", "meta", "link"];

/// The words a reader reads in a piece of the renderer's own HTML, as Markdown: a heading's level
/// as `#`s, list items as `- ` or `1. `, a table's rows as `|` cells and preformatted text
/// fenced. Attributes, buttons, scripts, styles and what only a screen reader hears are left out.
fn reader_text(html: &str) -> String {
    let mut out = Lines::default();
    // the element being skipped, and how many of its kind are open inside the walk
    let mut skip: Option<(String, usize)> = None;
    let mut pre = false;
    let mut rest = html;
    loop {
        let (text, tag) = match rest.find('<') {
            Some(i) => {
                let close = rest[i..].find('>').map_or(rest.len(), |e| i + e);
                (&rest[..i], Some(&rest[i + 1..close]))
            }
            None => (rest, None),
        };
        if skip.is_none() {
            let text = decode(text);
            if pre {
                out.cur.push_str(&text);
            } else {
                // a `|` in a cell would end the cell
                let line_start = out.cur.trim().is_empty() && !out.prefix.starts_with('#');
                let text = md_escape(&text, line_start);
                if out.kind == Some(Line::Row) {
                    out.cur.push_str(&text.replace('|', "\\|"));
                } else {
                    out.cur.push_str(&text);
                }
            }
        }
        let Some(tag) = tag else { break };
        rest = rest.get(text.len() + tag.len() + 2..).unwrap_or_default();
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if let Some((skipped, depth)) = &mut skip {
            if *skipped == name {
                if !closing {
                    *depth += 1;
                } else if *depth == 1 {
                    skip = None;
                } else {
                    *depth -= 1;
                }
            }
            continue;
        }
        if !closing && unseen(&name, tag) && !VOID.contains(&name.as_str()) {
            skip = Some((name, 1));
            continue;
        }
        if pre {
            // the highlighter's spans are inline; the text keeps its own lines
            if closing && name == "pre" {
                let code = std::mem::take(&mut out.cur);
                // a fence longer than any run of backticks in the code cannot be closed by it
                let longest = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
                let fence = "`".repeat(longest.saturating_add(1).max(3));
                out.done.push((
                    Line::Fence,
                    format!("{fence}\n{}\n{fence}", code.trim_end_matches('\n')),
                ));
                pre = false;
            }
            continue;
        }
        match (name.as_str(), closing) {
            ("pre", false) => {
                out.flush();
                pre = true;
            }
            ("ul", false) => out.lists.push(None),
            ("ol", false) => out.lists.push(Some(
                attr(tag, "start").and_then(|s| s.parse().ok()).unwrap_or(1),
            )),
            ("ul" | "ol", true) => {
                out.end();
                out.lists.pop();
            }
            ("li", false) => {
                let indent = "  ".repeat(out.lists.len().saturating_sub(1));
                let marker = match out.lists.last_mut() {
                    Some(Some(n)) => {
                        let marker = format!("{n}. ");
                        *n += 1;
                        marker
                    }
                    _ => "- ".to_string(),
                };
                out.start(Line::Item, indent + &marker);
            }
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                let level = usize::from(name.as_bytes()[1] - b'0');
                out.start(Line::Paragraph, "#".repeat(level) + " ");
            }
            ("tr", false) => {
                out.start(Line::Row, String::new());
                out.cells = 0;
            }
            ("td" | "th", false) => {
                out.cur.push_str(if out.cells == 0 { "| " } else { " | " });
                out.cells += 1;
            }
            ("tr", true) => {
                out.cur.push_str(" |");
                out.end();
            }
            ("thead", true) => {
                out.end();
                let rule = format!("|{}", " --- |".repeat(out.cells.max(1)));
                out.done.push((Line::Row, rule));
            }
            ("li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => out.end(),
            (
                "p" | "div" | "dl" | "dt" | "dd" | "table" | "caption" | "figure" | "figcaption"
                | "aside" | "details" | "summary" | "blockquote",
                _,
            ) => out.flush(),
            // a line break keeps its row, item or paragraph: it reads as a space
            ("br", _) => out.cur.push(' '),
            _ => {}
        }
    }
    out.flush();
    out.text()
}

/// One page's part of `llms-full.txt`: the pieces [`full_text`] writes for it, in order. A
/// render worker makes it with the page, and the build writes the parts in page order.
#[derive(Default)]
pub(crate) struct FullPart(Vec<String>);

/// The part of `llms-full.txt` of page `p`: a folder's or doc's title and its own words; none
/// for any other page.
pub(crate) fn full_part(p: &PageContext) -> FullPart {
    let mut out = FullPart::default();
    if !matches!(p.kind, "doc" | "folder") {
        return out;
    }
    out.0
        .push(format!("# {}\n\n", md_text(&one_line(&p.title))));
    let mut parts: Vec<Cow<str>> = vec![];
    if let Some(f) = &p.body.folder {
        parts.extend(
            f.description_html
                .as_deref()
                .map(|d| Cow::Owned(format!("<p>{d}</p>"))),
        );
    }
    if let Some(d) = &p.body.doc {
        parts.extend(d.lede.as_deref().map(|l| Cow::Owned(format!("<p>{l}</p>"))));
    }
    parts.extend(p.items.iter().map(|i| Cow::Borrowed(i.html.as_str())));
    for part in parts {
        let text = reader_text(&part);
        if !text.is_empty() {
            out.0.push(text);
            out.0.push("\n\n".to_string());
        }
    }
    out
}

/// The text of `llms-full.txt`, at most `cap` bytes: every folder's and doc's own words, the
/// pages' `parts` ([`full_part`]) in tree order. The text ends in one newline, after its last
/// words.
fn full_text<'p>(
    parts: impl IntoIterator<Item = &'p FullPart>,
    site_name: &str,
    description: Option<&str>,
    version: &version::Label,
    cap: usize,
) -> Result<(String, Range<usize>), Over> {
    let (head, at) = head(site_name, description, version);
    // room is kept for the closing newline
    let mut t = Trimmed {
        t: Capped::new(cap.saturating_sub(1)),
        tail: String::new(),
    };
    t.push_str(&head)?;
    for piece in parts.into_iter().flat_map(|p| &p.0) {
        t.push_str(piece)?;
    }
    let mut t = t.t;
    t.cap = cap;
    t.push_str("\n")?;
    Ok((t.s, at))
}

/// The bytes of `llms.txt`, and where the label's text is in them; refused when they would
/// take more than `cap` bytes.
pub(crate) fn index_bytes(
    site: &Site,
    pages: &[PageContext],
    site_name: &str,
    description: Option<&str>,
    version: &version::Label,
    cap: usize,
) -> Result<(Vec<u8>, Range<usize>), Over> {
    let (t, at) = index_text(site, pages, site_name, description, version, cap)?;
    Ok((t.into_bytes(), at))
}

/// The bytes of `llms-full.txt`, and where the label's text is in them; refused when they
/// would take more than `cap` bytes.
pub(crate) fn full_bytes(
    pages: &[PageContext],
    site_name: &str,
    description: Option<&str>,
    version: &version::Label,
    cap: usize,
) -> Result<(Vec<u8>, Range<usize>), Over> {
    let parts: Vec<FullPart> = pages.iter().map(full_part).collect();
    full_bytes_of(&parts, site_name, description, version, cap)
}

/// [`full_bytes`] from the pages' parts ([`full_part`]), in page order.
pub(crate) fn full_bytes_of(
    parts: &[FullPart],
    site_name: &str,
    description: Option<&str>,
    version: &version::Label,
    cap: usize,
) -> Result<(Vec<u8>, Range<usize>), Over> {
    let (t, at) = full_text(parts, site_name, description, version, cap)?;
    Ok((t.into_bytes(), at))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fix round 2: a capped text refuses the piece that would take it over its cap, and its
    /// buffer never grows past the cap.
    #[test]
    fn hpb6_capped_text_refuses_before_it_grows_past_its_cap() {
        let mut t = Capped::new(10);
        t.push_str("abcd").unwrap();
        t.push_str("efghij").unwrap();
        assert_eq!(t.s, "abcdefghij");
        assert!(t.s.capacity() <= 10, "{}", t.s.capacity());
        let o = t.push_str("k").unwrap_err();
        assert_eq!((t.s.as_str(), o.held), ("abcdefghij", t.s.capacity()));
        let mut t = Capped::new(5);
        assert!(t.push_str("abcdef").is_err());
        assert_eq!(t.s.capacity(), 0);
    }

    /// Fix round 2: trimmed text is the pieces' `trim_end`, written as it goes: whitespace that
    /// ends the text never takes room.
    #[test]
    fn hpb6_trimmed_text_holds_back_trailing_whitespace() {
        let pieces = ["# a\n\n", "words", "\n\n", " \t", "# \n\n"];
        let all: String = pieces.concat();
        let mut t = Trimmed {
            t: Capped::new(all.trim_end().len()),
            tail: String::new(),
        };
        for p in pieces {
            t.push_str(p).unwrap();
        }
        assert_eq!(t.t.s, all.trim_end());
        let mut t = Trimmed {
            t: Capped::new(all.trim_end().len() - 1),
            tail: String::new(),
        };
        assert!(pieces.iter().try_for_each(|p| t.push_str(p)).is_err());
    }

    #[test]
    fn plain_text_drops_tags_and_decodes_what_escape_wrote() {
        assert_eq!(
            plain("A <a href=\"x\" title=\"t\">link</a> &amp; &lt;b&gt; it&#39;s<br>fine"),
            "A link & <b> it's fine"
        );
    }

    #[test]
    fn msw12_a_line_break_does_not_end_a_row_an_item_or_a_paragraph() {
        assert_eq!(
            reader_text("<table><tbody><tr><td>one<br>two</td><td>2</td></tr></tbody></table>"),
            "| one two | 2 |"
        );
        assert_eq!(
            reader_text("<ol><li>first<br>still first</li><li>second</li></ol>"),
            "1. first still first\n2. second"
        );
        assert_eq!(reader_text("<p>a<br>b</p>"), "a b");
    }

    #[test]
    fn msw12_a_fence_is_longer_than_any_backtick_run_in_the_code() {
        assert_eq!(
            reader_text("<pre><code>```py\nx = 1\n```</code></pre>"),
            "````\n```py\nx = 1\n```\n````"
        );
    }

    #[test]
    fn msw12_a_numbered_list_keeps_its_start() {
        assert_eq!(
            reader_text("<ol start=\"3\"><li>three</li><li>four</li></ol>"),
            "3. three\n4. four"
        );
    }

    #[test]
    fn msw12_author_text_in_a_list_item_is_not_a_heading_or_a_marker() {
        assert_eq!(reader_text("<ul><li># x</li></ul>"), "- \\# x");
        assert_eq!(reader_text("<ol><li>2. x</li></ol>"), "1. 2\\. x");
        assert_eq!(reader_text("<h2>1. Scope</h2>"), "## 1. Scope");
    }

    #[test]
    fn llms1_an_inline_tag_is_not_a_word_break() {
        assert_eq!(
            plain(
                "Type <code>get sword</code> or <code>go north</code>; a <a href=\"x\">token</a>, \
                <code>?</code>, <em>stands</em>.<p>Next</p>"
            ),
            "Type get sword or go north; a token, ?, stands. Next"
        );
    }

    #[test]
    fn a_link_text_cannot_close_the_link_or_open_a_destination() {
        assert_eq!(link_text("a](javascript:x)\nb"), "a  javascript:x  b");
    }

    #[test]
    fn llms1_reader_text_keeps_headings_lists_tables_and_code_and_drops_what_no_one_sees() {
        let html = "<h2 class=\"section-title\">The <code>case</code> clause</h2>\
            <p>A <a href=\"x.html\" title=\"Doc\">guard</a> &amp; a <strong>pattern</strong>.</p>\
            <ul><li>one</li><li>two<ol><li>first</li></ol></li></ul>\
            <div class=\"table-wrap\"><table><caption>Table 1</caption><thead><tr><th>A</th>\
            <th>B</th></tr></thead><tbody><tr><td>a | b</td><td>2</td></tr></tbody></table></div><ul><li></li></ul><h3></h3>\
            <div class=\"code-block\"><div class=\"code-head\"><span class=\"lang\">Python</span>\
            <button type=\"button\" class=\"tool copy-code\" aria-label=\"Copy code\">Copy</button>\
            </div><pre class=\"code\"><code><span class=\"k\">if</span> x &lt; 1:\n    pass</code>\
            </pre></div><figure class=\"diagram\"><p class=\"visually-hidden\">Alt</p>\
            <div class=\"diagram-canvas\" aria-hidden=\"true\"><pre class=\"mermaid\">A#91;x#93;\
            </pre></div><figcaption>Alt</figcaption></figure>";
        assert_eq!(
            reader_text(html),
            "## The case clause\n\nA guard & a pattern.\n\n- one\n- two\n  1. first\n\n\
             Table 1\n\n| A | B |\n| --- | --- |\n| a \\| b | 2 |\n\nPython\n\n\
             ```\nif x < 1:\n    pass\n```\n\nAlt"
        );
    }

    #[test]
    fn dgm6_a_diagrams_open_link_adds_no_words() {
        // ruling task-6: the open link is a reader control (D-3BM8P), like the Copy button;
        // another class, or the same words as authored text, still read
        let html = "<figure class=\"diagram\" data-lang=\"mermaid\"><p class=\"visually-hidden\">Alt</p>\
            <p class=\"diagram-open\"><a href=\"assets/diagrams/x.svg\">open full size</a></p>\
            <figcaption>Alt</figcaption></figure><p class=\"diagram-opener\">Kept</p>\
            <p class=\"note\"><a href=\"x.svg\">open full size</a></p><p>open full size</p>";
        assert_eq!(
            reader_text(html),
            "Alt\n\nKept\n\nopen full size\n\nopen full size"
        );
    }

    #[test]
    fn llms1_reader_text_drops_scripts_styles_and_templates() {
        let html = "<p>Before</p><script>var x = \"<p>no</p>\";</script><style>.a{color:red}</style>\
            <template><p>Later</p></template><figure><svg viewBox=\"0 0 1 1\"><style>text{fill:red}\
            </style><text>Label</text></svg><figcaption>After</figcaption></figure>";
        assert_eq!(reader_text(html), "Before\n\nLabel\n\nAfter");
    }

    #[test]
    fn llms1_a_link_keeps_its_words_whatever_its_href_or_title_says() {
        let html = "<p>Screen readers hear <a href=\"#the-visually-hidden-pattern\" \
            title=\"Accessibility \u{203a} The visually-hidden pattern\">The visually-hidden \
            pattern</a> when the text is off screen; see also <a href=\"https://example.invalid/\
            visually-hidden/\" title=\"x aria-hidden=&quot;true&quot; visually-hidden\">the \
            pattern</a>.</p><p class=\"note visually-hidden\">Gone</p>\
            <span data-x=\"class=visually-hidden\" aria-hidden=\"true\">Gone too</span>";
        assert_eq!(
            reader_text(html),
            "Screen readers hear The visually-hidden pattern when the text is off screen; see \
             also the pattern."
        );
    }
}
