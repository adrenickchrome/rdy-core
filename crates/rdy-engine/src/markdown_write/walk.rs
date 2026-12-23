//! The walk over the sent text, one top-level block at a time. A block that starts with an
//! anchor is a stored block; an end mark outside a block closes a section or a block; the text
//! between them is new and goes to the import mapping as one run.
use super::forms::{self, Form};
use super::{Changes, Mark, Node, NodeBlock, Row, cut_refusal, entry, refusal, write_limit};
use crate::Materialized;
use crate::error::RdyError;
use crate::markdown_import::{
    BlockKind, MAX_UNMAPPED, UNMAPPED_ROWS, UnmappedKind, content_fields, first_block, kept_blocks,
    limit_error,
};
use crate::tool_reads::markdown;
use rdy_model::{Block, BlockId, FieldValue, decision, tree};
use rdy_schema::{Pack, TypeClass};
use std::collections::{BTreeMap, BTreeSet};

/// What the walk gives: the nodes, the unmapped rows and the anchors that are still in the text
/// ([`super::DocTree::still_anchored`]).
type Walked = (Vec<Node>, Vec<Row>, BTreeSet<BlockId>);

/// A section that is open at the walk's position.
struct Section {
    level: usize,
    node: usize,
    /// `None` for a new section, which no end mark names.
    id: Option<BlockId>,
}

/// The last anchored block without an end mark in the read. An end mark that the writer added
/// may still close it, so it is read once the walk knows where it ends.
struct Open<'a> {
    node: usize,
    block: &'a Block,
    /// Its anchor's line, the text after the anchor and the end of its text.
    start: usize,
    rest: usize,
    end: usize,
}

pub(super) struct Walk<'a> {
    pack: &'a Pack,
    stored: &'a Materialized,
    statuses: &'a BTreeMap<BlockId, String>,
    doc: &'a BlockId,
    /// The doc and every block under it.
    blocks: BTreeMap<&'a BlockId, &'a Block>,
    /// The blocks and sections whose read has an end mark.
    marked: BTreeSet<BlockId>,
    /// The text up to the doc end mark.
    text: &'a str,
    nodes: Vec<Node>,
    sections: Vec<Section>,
    /// The anchors the text has given.
    anchored: BTreeSet<&'a BlockId>,
    /// The sections that their end mark closed.
    closed: BTreeSet<BlockId>,
    /// The marked blocks: each from its recognized anchor to the end of its own end mark line.
    inside: Vec<(usize, usize)>,
    open: Option<Open<'a>>,
    /// The start of the run of new text.
    run: Option<usize>,
    /// The first anchor after `open` that names no block of the doc. It is `open`'s own text
    /// when an end mark of `open` follows.
    unknown: Option<RdyError>,
    rows: BTreeSet<(usize, UnmappedKind)>,
    /// The new blocks, toward the block bound.
    count: usize,
    /// The last offset whose line was asked, and that line.
    line: (usize, usize),
}

/// The line at `from`, without its line break, and the start of the next line.
fn line_at(text: &str, from: usize) -> (&str, usize) {
    match text[from..].find('\n') {
        Some(i) => (&text[from..from + i], from + i + 1),
        None => (&text[from..], text.len()),
    }
}

/// The start of the first line at or after the line start `from` that is not blank.
pub(super) fn skip_blank(text: &str, mut from: usize) -> usize {
    while from < text.len() {
        let (line, next) = line_at(text, from);
        if !line.trim().is_empty() {
            break;
        }
        from = next;
    }
    from
}

/// Where the walk goes on after a block that ends at `end`: the next line, unless `end` is not
/// at the end of its line.
fn after(text: &str, end: usize) -> usize {
    if text[..end].ends_with('\n') {
        return end;
    }
    let (rest, next) = line_at(text, end);
    if rest.trim().is_empty() { next } else { end }
}

/// The id of the backtick anchor that starts `line`, and the offset in the line after it.
fn code_span_id(line: &str) -> Option<(BlockId, usize)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let inner = t.strip_prefix('`')?;
    let n = inner.find('`')?;
    let id = BlockId::parse(&inner[..n]).ok()?;
    let rest = &inner[n + 1..];
    (rest.is_empty() || rest.starts_with(char::is_whitespace))
        .then(|| (id, line.len() - rest.len()))
}

/// The id of a code span that is the first thing on `line`, behind any blanks, quote marks,
/// list markers and emphasis characters. It takes every line that [`code_span_id`] takes, and
/// more: whatever follows the span.
fn leading_anchor(line: &str) -> Option<BlockId> {
    let mut rest = line;
    loop {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix(['>', '-', '+', '*', '_', '~']) {
            rest = r;
            continue;
        }
        // the marker of an ordered list item, or of a task
        let number = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let ordered = (number.len() < rest.len())
            .then(|| number.strip_prefix(['.', ')']))
            .flatten();
        let task = ["[ ]", "[x]", "[X]"]
            .iter()
            .find_map(|m| rest.strip_prefix(m));
        match ordered.or(task) {
            Some(r) => rest = r,
            None => break,
        }
    }
    let span = rest.strip_prefix('`')?.trim_start_matches('`').trim_start();
    let (id, _) = span.split_once('`')?;
    BlockId::parse(id.trim_end()).ok()
}

impl<'a> Walk<'a> {
    pub(super) fn new(
        pack: &'a Pack,
        stored: &'a Materialized,
        statuses: &'a BTreeMap<BlockId, String>,
        doc: &'a Block,
        order: &[&'a Block],
        text: &'a str,
    ) -> Walk<'a> {
        let mut marked = BTreeSet::new();
        for (i, b) in order.iter().enumerate() {
            let next = order.get(i + 1).copied();
            let marks = markdown::end_marks(stored, b, &entry(stored, b, statuses), next);
            for mark in marks.lines().filter_map(Mark::of) {
                if let Mark::End { id, .. } = mark {
                    marked.insert(id);
                }
            }
        }
        Walk {
            pack,
            stored,
            statuses,
            doc: &doc.id,
            blocks: order.iter().map(|&b| (&b.id, b)).collect(),
            marked,
            text,
            nodes: vec![],
            sections: vec![],
            anchored: BTreeSet::from([&doc.id]),
            closed: BTreeSet::new(),
            inside: vec![],
            open: None,
            run: None,
            unknown: None,
            rows: BTreeSet::new(),
            count: 0,
            line: (0, 1),
        }
    }

    fn not_in_doc(&self, id: &BlockId) -> RdyError {
        refusal(
            format!("anchor {id} is not in doc {}", self.doc),
            "remove the anchor: a block with no anchor is new",
        )
    }

    /// Whether `id` can be an anchor: a block of the doc, or an id of a type of the pack.
    fn is_id(&self, id: &BlockId) -> bool {
        self.blocks.contains_key(id) || self.pack.type_for_prefix(id.prefix()).is_some()
    }

    fn backtick_anchor(&self, line: &str) -> Option<(BlockId, usize)> {
        code_span_id(line).filter(|(id, _)| self.is_id(id))
    }

    /// The anchor of a decision, which the read puts inside its quote.
    fn quote_anchor(&self, line: &str) -> Option<(BlockId, usize)> {
        let t = line.trim_start_matches(' ');
        if line.len() - t.len() > 3 {
            return None;
        }
        let quoted = t.strip_prefix('>')?;
        let quoted = quoted.strip_prefix(' ').unwrap_or(quoted);
        let (id, at) = self.backtick_anchor(quoted)?;
        let stored_decision = self
            .blocks
            .get(&id)
            .is_some_and(|b| b.block_type == decision::DECISION);
        (stored_decision || quoted[at..].starts_with(" decision ["))
            .then(|| (id, line.len() - quoted.len() + at))
    }

    /// Whether a line starts with an anchor or is a mark.
    fn marks_a_block(&self, line: &str) -> bool {
        Mark::of(line).is_some()
            || self.backtick_anchor(line).is_some()
            || self.quote_anchor(line).is_some()
    }

    /// Walks the text from `from`.
    pub(super) fn run(mut self, from: usize) -> Result<Walked, RdyError> {
        let text = self.text;
        let mut pos = from;
        loop {
            pos = skip_blank(text, pos);
            if pos >= text.len() {
                break;
            }
            let (line, next_line) = line_at(text, pos);
            let next = match Mark::of(line) {
                Some(mark) => {
                    self.mark(pos, next_line, mark)?;
                    next_line
                }
                None => match self
                    .quote_anchor(line)
                    .map(|a| (a, true))
                    .or_else(|| self.backtick_anchor(line).map(|a| (a, false)))
                {
                    Some(((id, at), quote)) => self.anchor(pos, id, pos + at, quote)?,
                    None => self.unanchored(pos)?,
                },
            };
            // every step moves on
            pos = if next > pos { next } else { next_line };
        }
        self.settle(text.len())?;
        if let Some(id) = self.marked.iter().find(|id| {
            self.blocks
                .get(id)
                .is_some_and(|b| b.block_type == "section")
                && self.anchored.contains(id)
                && !self.closed.contains(id)
        }) {
            return Err(refusal(
                format!("the end mark of {id} is missing"),
                format!(
                    "keep the line `/{id}` after the last block of the section, after a blank line"
                ),
            ));
        }
        let still_anchored = self.still_anchored();
        let rows = self
            .rows
            .into_iter()
            .map(|(line, kind)| Row { line, kind })
            .collect();
        Ok((self.nodes, rows, still_anchored))
    }

    /// The blocks of the doc whose anchor is on a line that no marked block holds: a content
    /// block's [`leading_anchor`], a section's `{#<id>}` anywhere.
    fn still_anchored(&mut self) -> BTreeSet<BlockId> {
        self.inside.sort_unstable();
        let mut inside = self.inside.iter().peekable();
        let mut out = BTreeSet::new();
        let mut at = 0;
        // a lone CR ends a Markdown line too
        for line in self.text.split_inclusive(['\n', '\r']) {
            let start = at;
            at += line.len();
            while inside.next_if(|&&(_, end)| end <= start).is_some() {}
            if inside.peek().is_some_and(|&&(from, _)| from <= start) {
                continue;
            }
            let content = leading_anchor(line).map(|id| (id, false));
            let sections = line.split("{#").skip(1).filter_map(|rest| {
                let (id, _) = rest.split_once('}')?;
                BlockId::parse(id).ok().map(|id| (id, true))
            });
            for (id, heading) in content.into_iter().chain(sections) {
                if self
                    .blocks
                    .get(&id)
                    .is_some_and(|b| (b.block_type == "section") == heading)
                {
                    out.insert(id);
                }
            }
        }
        out
    }

    /// An end mark or a cut mark outside a block, on the line at `pos`; `next` is the line after.
    fn mark(&mut self, pos: usize, next: usize, mark: Mark) -> Result<(), RdyError> {
        let (id, digest) = match mark {
            Mark::Cut(id) => return Err(cut_refusal(&id)),
            Mark::End { id, digest } => (id, digest),
        };
        if digest.is_none() {
            if self.open.as_ref().is_some_and(|o| o.block.id == id) {
                // the text up to the mark is the block's, whatever it holds
                self.run = None;
                self.unknown = None;
                if let Some(o) = &mut self.open {
                    o.end = pos;
                    self.inside.push((o.start, next));
                }
                return self.settle(pos);
            }
            self.settle(pos)?;
            if let Some(i) = self
                .sections
                .iter()
                .rposition(|s| s.id.as_ref() == Some(&id))
            {
                self.sections.truncate(i);
                self.closed.insert(id);
                return Ok(());
            }
        }
        let target = match digest {
            Some(d) => format!("{id}@{d}"),
            None => id.to_string(),
        };
        Err(refusal(
            format!("end mark `/{target}` has no open anchor"),
            "keep each end mark after its block or section, or remove the line",
        ))
    }

    /// The stored block that the anchor `id` names, given for the first time.
    fn claim(&mut self, id: &BlockId) -> Result<&'a Block, RdyError> {
        let Some(&b) = self.blocks.get(id) else {
            return Err(self.not_in_doc(id));
        };
        if !self.anchored.insert(&b.id) {
            return Err(refusal(
                format!("anchor {id} is given twice"),
                "keep one anchor for each block; a block with no anchor is new",
            ));
        }
        Ok(b)
    }

    /// The content anchor `id` of the block at `pos`, whose text goes on at `rest`. Gives where
    /// the walk goes on.
    fn anchor(
        &mut self,
        pos: usize,
        id: BlockId,
        rest: usize,
        quote: bool,
    ) -> Result<usize, RdyError> {
        let text = self.text;
        if !quote && !self.blocks.contains_key(&id) && self.open.is_some() {
            let e = self.not_in_doc(&id);
            self.unknown.get_or_insert(e);
            return self.unanchored(pos);
        }
        self.settle(pos)?;
        let b = self.claim(&id)?;
        let container = b.block_type == tree::DOC || b.block_type == "section";
        if (container && !b.is_redacted()) || (quote && b.block_type != decision::DECISION) {
            return Err(wrong_form(b));
        }
        let node = self.push(NodeBlock::Anchored {
            id,
            changes: Changes::default(),
        });
        if self.marked.contains(&b.id) {
            let (end, next) = find_mark(text, rest, &b.id).ok_or_else(|| {
                refusal(
                    format!("the end mark of {} is missing", b.id),
                    format!(
                        "keep the line `/{}` after the block's text, after a blank line",
                        b.id
                    ),
                )
            })?;
            self.read(node, b, pos, rest, end)?;
            self.inside.push((pos, next));
            return Ok(next);
        }
        let end = if quote {
            let block = first_block(&text[pos..]).map_err(write_limit)?;
            block.map_or(rest, |b| rest.max(pos + b.end))
        } else {
            let starts = |line: &str| self.marks_a_block(line);
            let form = Form::of(&b.block_type);
            rest + forms::extent(form, &text[rest..], &b.body, starts).map_err(write_limit)?
        };
        self.open = Some(Open {
            node,
            block: b,
            start: pos,
            rest,
            end,
        });
        Ok(after(text, end))
    }

    /// What the text of the anchored block `b` changes.
    fn read(
        &mut self,
        node: usize,
        b: &Block,
        start: usize,
        rest: usize,
        end: usize,
    ) -> Result<(), RdyError> {
        let supporting = self.pack.class_of(&b.block_type) == TypeClass::Supporting;
        let read = if supporting || b.is_redacted() {
            // never written: the text is the read's, or the write is refused
            let shown = entry(self.stored, b, self.statuses);
            if lines(self.text[start..end].trim_start()) != lines(&shown) {
                return Err(match b.is_redacted() {
                    true => refusal(
                        format!("{} holds removed content, and its text changed", b.id),
                        "keep its text as read",
                    ),
                    false => refusal(
                        format!(
                            "{} ({}) is a supporting block, and its text changed",
                            b.id, b.block_type
                        ),
                        "keep its text as read; change it with an update op; if the block changed after your read, read the doc again",
                    ),
                });
            }
            Changes::default()
        } else {
            forms::changes(b, &self.text[rest..end]).ok_or_else(|| wrong_form(b))?
        };
        if let NodeBlock::Anchored { changes, .. } = &mut self.nodes[node].block {
            *changes = read;
        }
        Ok(())
    }

    /// A block at `pos` that starts with no content anchor: a section's heading, or new text.
    fn unanchored(&mut self, pos: usize) -> Result<usize, RdyError> {
        let text = self.text;
        let rest = &text[pos..];
        let Some(block) = first_block(rest).map_err(write_limit)? else {
            return Ok(text.len());
        };
        let next = after(text, pos + block.end);
        if let BlockKind::Heading { level } = block.kind {
            let content = heading_source(&rest[..block.end]);
            let anchor = content.strip_suffix('}').and_then(|c| c.rsplit_once("{#"));
            if let Some((title, id)) = anchor
                && let Ok(id) = BlockId::parse(id)
                && self.is_id(&id)
            {
                self.heading(pos, level, title.trim(), id)?;
                return Ok(next);
            }
        }
        self.run.get_or_insert(pos);
        Ok(next)
    }

    /// The heading of the stored section `id`.
    fn heading(
        &mut self,
        pos: usize,
        level: usize,
        title: &str,
        id: BlockId,
    ) -> Result<(), RdyError> {
        self.settle(pos)?;
        let b = self.claim(&id)?;
        if b.block_type != "section" || b.is_redacted() {
            return Err(wrong_form(b));
        }
        let mut changes = Changes::default();
        if title != b.field_str("title").unwrap_or("").trim() {
            changes
                .set
                .insert("title".into(), FieldValue::Str(title.into()));
        }
        self.close_to(level);
        let node = self.push(NodeBlock::Anchored {
            id: id.clone(),
            changes,
        });
        self.sections.push(Section {
            level,
            node,
            id: Some(id),
        });
        Ok(())
    }

    /// Closes each section at `level` or deeper, as a heading does.
    fn close_to(&mut self, level: usize) {
        while self.sections.last().is_some_and(|s| s.level >= level) {
            self.sections.pop();
        }
    }

    fn push(&mut self, block: NodeBlock) -> usize {
        let parent = self.sections.last().map(|s| s.node);
        self.nodes.push(Node { parent, block });
        self.nodes.len() - 1
    }

    /// Reads the open block and then maps the run of new text that ends at `at`.
    fn settle(&mut self, at: usize) -> Result<(), RdyError> {
        if let Some(o) = self.open.take() {
            self.read(o.node, o.block, o.start, o.rest, o.end)?;
        }
        if let Some(start) = self.run.take() {
            self.map_new(start, at)?;
        }
        match self.unknown.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// The line of `offset`, which only grows.
    fn line_of(&mut self, offset: usize) -> usize {
        let (at, line) = self.line;
        let breaks = self.text.as_bytes()[at..offset]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        self.line = (offset, line + breaks);
        line + breaks
    }

    /// The new blocks of the text from `start` to `end`, by the import mapping.
    fn map_new(&mut self, start: usize, end: usize) -> Result<(), RdyError> {
        let first = self.line_of(start);
        let kept = kept_blocks(&self.text[start..end], &mut self.count).map_err(write_limit)?;
        for (line, kind) in kept.rows {
            self.rows.insert((first + line - 1, kind));
            if self.rows.len() > MAX_UNMAPPED {
                return Err(write_limit(limit_error(UNMAPPED_ROWS)));
            }
        }
        for (level, content) in kept.blocks {
            let block_type = content.block_type();
            if self.pack.class_of(block_type) == TypeClass::Supporting {
                return Err(refusal(
                    format!(
                        "the new text at line {first} holds a {block_type} block, a supporting type"
                    ),
                    "create a supporting block with a create op",
                ));
            }
            // kept text holds no reference of the import's own
            let (mut fields, body) = content_fields(&content, &|_| String::new());
            if block_type == "table" {
                // GFM: `\|` in a cell is a pipe
                fields.values_mut().for_each(unescape_pipes);
            }
            if let Some(level) = level {
                self.close_to(level);
            }
            let node = self.push(NodeBlock::New {
                block_type,
                fields,
                body,
            });
            if let Some(level) = level {
                self.sections.push(Section {
                    level,
                    node,
                    id: None,
                });
            }
        }
        Ok(())
    }
}

/// `text` without its outer blank lines and each line's trailing blanks.
fn lines(text: &str) -> Vec<&str> {
    forms::trimmed_body(text)
        .lines()
        .map(str::trim_end)
        .collect()
}

fn unescape_pipes(v: &mut FieldValue) {
    match v {
        FieldValue::Str(s) => *s = s.replace("\\|", "|"),
        FieldValue::List(items) => items.iter_mut().for_each(unescape_pipes),
        _ => {}
    }
}

/// The source of a heading's text, as written: after the `#`s of its line and before a closing
/// run of them, or the lines above a setext underline.
fn heading_source(block: &str) -> &str {
    let block = block.trim();
    if let Some(rest) = block.strip_prefix('#') {
        let text = rest.trim_start_matches('#').trim();
        let open = text.trim_end_matches('#');
        return match open.ends_with([' ', '\t']) {
            true => open.trim_end(),
            false => text,
        };
    }
    block
        .rsplit_once('\n')
        .map_or(block, |(text, _)| text.trim_end())
}

fn wrong_form(b: &Block) -> RdyError {
    refusal(
        format!(
            "the text of {} does not have the read's form for type {}",
            b.id, b.block_type
        ),
        "keep the form of the read for that block, or remove its anchor to replace it",
    )
}

/// The end mark of block `id` after the line that holds `from`: the start of its line, which
/// follows a blank line, and of the line after it.
fn find_mark(text: &str, from: usize, id: &BlockId) -> Option<(usize, usize)> {
    let mark = format!("`/{id}`");
    let (_, mut at) = line_at(text, from);
    let mut blank = false;
    while at < text.len() {
        let (line, next) = line_at(text, at);
        if blank && line.trim_end() == mark {
            return Some((at, next));
        }
        blank = line.trim().is_empty();
        at = next;
    }
    None
}
