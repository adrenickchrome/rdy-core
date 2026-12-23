//! The replies of `rdy_read`, `rdy_search`, `rdy_overview`, `rdy_query`, `rdy_tags`,
//! `rdy_log`, `rdy_links`, `rdy_trace` and `rdy_brief`, built from a read state, a scope and the
//! parameters (rpl38). The MCP tools keep the
//! session, the session view, the cursor cache, brief registration and the facts of their
//! process; the adapter calls the same builders, so a reply is one value whichever door asks for
//! it. A reply here carries no transport `reminder`.

pub mod markdown;

use crate::brief::{BriefRegistry, Briefing, e_page_alone};
use crate::code_brief::e_code_path_alone;
use crate::diff_request::DIFF_DEFAULT_TOKENS;
use crate::error::{
    E_BAD_INPUT, E_INTERNAL, E_LIMIT, E_NOT_FOUND, E_REDACTION_BUDGET, E_UNKNOWN_BLOCK,
    REDACTION_BUDGET_MESSAGE,
};
use crate::filter::QUERY_DEFAULT_TOKENS;
use crate::landing_check::CheckInputs;
use crate::search::{DEFAULT_SEARCH_TOKENS, SearchInput, SearchQuery};
use crate::trace::{TRACE_DEFAULT_DEPTH, TRACE_DEFAULT_TOKENS, TraceOptions, check_depth};
use crate::{
    Coverage, RdyError, ReadState, Scope, TreeNode, block_to_yaml, code_lines, compact_summary,
    proposal_text,
};
use rdy_model::{BlockId, Hash};
use rdy_store::sync_state::KIND_VIEW;
use serde::Serialize;
use serde_json::{Value, json};

/// The largest `max_tokens` any read may ask for.
pub const MAX_TOKENS_LIMIT: usize = 100_000;

/// The longest pattern `rdy_read` accepts, in characters.
pub const MAX_PATTERN: usize = 1024;

/// The most text, in bytes, a `/regex/` read matches against. Every page call runs the pattern
/// over the whole read while it holds the session lock, so the text is capped.
pub const READ_REGEX_HAYSTACK_MAX: usize = 4 * 1024 * 1024;

/// Refuses a `max_tokens` over [`MAX_TOKENS_LIMIT`].
pub fn check_tokens(max_tokens: Option<usize>) -> Result<(), RdyError> {
    match max_tokens {
        Some(n) if n > MAX_TOKENS_LIMIT => Err(RdyError::new(
            E_LIMIT,
            format!("max_tokens {n} is over the limit of {MAX_TOKENS_LIMIT}"),
            format!("ask for at most {MAX_TOKENS_LIMIT} tokens and page through the rest"),
        )),
        _ => Ok(()),
    }
}

/// The scope a tool reads, resolved on the state the tool reads (`read`), so that a view created
/// by a later publish is never accepted here and then read on a state without it. `view` is the
/// session view `s` resolves against, and the scope when `s` is none.
pub fn scope_of(view: &str, read: &ReadState, s: &Option<String>) -> Result<Scope, RdyError> {
    match s {
        // scope1: an unknown view is not found, unless it is this session's own view
        Some(text) => read.resolve_read_scope(text, Some(view)),
        // ses1: a reader session whose view is canon reads canon by default
        None if view == "canon" => Ok(Scope::Canon),
        None => Ok(Scope::View(view.to_string())),
    }
}

/// refv1: the scope and the block id of a read call whose `id` may be `id@version` or a ref line.
/// A pinned version reads under `tag:<version>`; an explicit scope that differs is refused.
pub fn read_target(
    view: &str,
    read: &ReadState,
    id: &str,
    scope: &Option<String>,
) -> Result<(Scope, BlockId), RdyError> {
    let (target, pinned) = pinned_target(id, scope)?;
    let scope = match pinned {
        Some(text) => read.resolve_read_scope(&text, Some(view))?,
        None => scope_of(view, read, scope)?,
    };
    let bid = read.resolve_id(&scope, &target)?;
    Ok((scope, bid))
}

/// The block text of a read call's `id`, and the scope text it reads under: `tag:<version>` for
/// a pinned version, else `scope` as given. An explicit scope that differs from the pin is
/// refused.
pub fn pinned_target(
    id: &str,
    scope: &Option<String>,
) -> Result<(String, Option<String>), RdyError> {
    let t = rdy_model::reference::parse_target(id)
        .map_err(|m| RdyError::new(E_BAD_INPUT, m, rdy_model::reference::BAD_REF_FIX))?;
    let pinned = t
        .scope_text(scope.as_deref())
        .map_err(|m| RdyError::new(E_BAD_INPUT, m, rdy_model::reference::PIN_CLASH_FIX))?;
    Ok((t.id, pinned))
}

/// What a read keeps: a substring (any case), or a `/regex/`.
pub enum Pattern {
    /// Lowercased.
    Substring(String),
    Regex(regex::Regex),
}

impl Pattern {
    pub fn parse(text: &str) -> Result<Pattern, RdyError> {
        if text.is_empty() {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "pattern is empty",
                "pass a substring, or /regex/",
            ));
        }
        if text.chars().count() > MAX_PATTERN {
            return Err(RdyError::new(
                E_BAD_INPUT,
                format!("pattern is longer than {MAX_PATTERN} characters"),
                "use a shorter pattern",
            ));
        }
        if text.len() >= 2 && text.starts_with('/') && text.ends_with('/') {
            let inner = &text[1..text.len() - 1];
            return crate::search::bounded_regex(inner, false)
                .map(Pattern::Regex)
                .map_err(|e| {
                    if e.code != E_BAD_INPUT {
                        return e;
                    }
                    let detail = e
                        .message
                        .strip_prefix("query is not a valid pattern: ")
                        .unwrap_or(&e.message);
                    RdyError::new(
                        E_BAD_INPUT,
                        format!("pattern is not a valid regex: {detail}"),
                        "write /regex/ in Rust regex syntax, or a plain substring",
                    )
                });
        }
        Ok(Pattern::Substring(text.to_lowercase()))
    }

    pub fn matches(&self, line: &str) -> bool {
        match self {
            Pattern::Substring(s) => line.to_lowercase().contains(s.as_str()),
            Pattern::Regex(r) => r.is_match(line),
        }
    }
}

/// The tokens `v` costs as JSON (4 bytes a token).
pub fn tokens_of(v: &Value) -> usize {
    serde_json::to_string(v).map(|s| s.len() / 4).unwrap_or(0)
}

/// Cuts the string at `k` until `obj` fits `max` tokens (or the string is empty), and marks it
/// `truncated`; `mark` records how many bytes were cut (it runs before each fit check).
pub fn cut_text(
    obj: &mut serde_json::Map<String, Value>,
    k: &str,
    max: usize,
    mark: impl Fn(&mut serde_json::Map<String, Value>, usize),
) {
    let text = obj[k].as_str().unwrap_or_default().to_string();
    let mut keep = (max * 4).saturating_sub(200).min(text.len());
    loop {
        let cut = (0..=keep)
            .rev()
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(0);
        obj.insert(k.to_string(), json!(text[..cut]));
        obj.insert("truncated".into(), json!(true));
        mark(obj, text.len() - cut);
        if tokens_of(&Value::Object(obj.clone())) <= max || cut == 0 {
            break;
        }
        keep = cut.saturating_sub((cut / 8).max(1));
    }
}

/// A read's blocks, one entry each in reading order (rpag1), after any pattern (rpat1).
pub struct ReadEntries {
    pub root: BlockId,
    pub format: String,
    pub entries: Vec<String>,
    /// The block of each entry.
    pub ids: Vec<BlockId>,
    pub sep: &'static str,
    pub conflict: Option<Value>,
    pub warnings: Vec<Value>,
    /// The entries kept, when a pattern is given.
    pub matched: Option<usize>,
    /// ab2: the as-built status of each entry's block, when it is a content block.
    pub as_built: Vec<Option<crate::as_built::AsBuilt>>,
    /// ab2: the as-built override warning of each entry's block, when it has one.
    pub as_built_warnings: Vec<Option<Value>>,
    /// Some for a markdown read of this project's blocks, whose cut block ends with a cut mark.
    /// It holds the doc end mark that follows an entry, by the entry's index; a page writes them
    /// only when it holds the whole read.
    pub marks: Option<std::collections::BTreeMap<usize, String>>,
}

impl ReadEntries {
    /// The page token: the whole hash of the query (the caller's serializable query) and of every
    /// entry.
    pub fn token(&self, q: &impl Serialize) -> String {
        let mut bytes = b"rdy-read-1\0".to_vec();
        bytes.extend(serde_json::to_vec(q).unwrap_or_default());
        bytes.push(0);
        bytes.extend(self.entries.join("\n\x1e").into_bytes());
        // ab2: a built-only change moves a status but no entry text: the read moved too
        bytes.push(0);
        bytes.extend(serde_json::to_vec(&self.as_built).unwrap_or_default());
        rdy_model::Hash::of(&bytes).to_string()
    }

    /// The bytes entry `i`'s page metadata takes: its `as_built` member and its warning, each
    /// with a comma.
    fn meta_bytes(&self, i: usize) -> usize {
        let status = self.as_built[i].as_ref().map_or(0, |s| {
            json_len(&json!(self.ids[i].to_string())) + 1 + json_len(&json!(s)) + 1
        });
        let warning = self.as_built_warnings[i]
            .as_ref()
            .map_or(0, |w| json_len(w) + 1);
        status + warning
    }
}

fn json_len(v: &Value) -> usize {
    serde_json::to_string(v).map_or(0, |t| t.len())
}

/// rpag1 with ab2's metadata: the end (exclusive) of the page that starts at `from`, the most
/// entries whose join with `sep`, JSON-escaped, plus their metadata bytes (`meta`) is at most
/// `budget_bytes`; never less than one entry while any is left. With no metadata it is
/// the mcp `page_entries`.
fn page_end(
    entries: &[String],
    meta: &[usize],
    from: usize,
    sep: &str,
    budget_bytes: usize,
) -> usize {
    if from >= entries.len() {
        return from;
    }
    let escaped = |t: &str| json_len(&json!(t)).saturating_sub(2);
    let sep_len = escaped(sep);
    let mut total = escaped(&entries[from]) + meta[from];
    let mut end = from + 1;
    while end < entries.len() {
        let next = total + sep_len + escaped(&entries[end]) + meta[end];
        if next > budget_bytes {
            break;
        }
        total = next;
        end += 1;
    }
    end
}

/// One page of a read, from entry `from`: the whole blocks that fit `max_tokens`. A cut read
/// carries `next`; a host that pages registers the read behind it. A doc end mark is written
/// only when the first page holds the whole read, and it counts in `max_tokens`.
pub fn read_page(read: &ReadEntries, token: &str, from: usize, max_tokens: Option<usize>) -> Value {
    let max = max_tokens.unwrap_or(4000);
    let mut out = json!({
        "id": read.root.to_string(),
        "format": read.format,
        "text": "",
    });
    if let Some(c) = read.conflict.clone() {
        out["conflict"] = c;
    }
    if !read.warnings.is_empty() {
        out["warnings"] = json!(read.warnings);
    }
    if let Some(n) = read.matched {
        out["matched"] = json!(n);
    }
    // the page's text gets what the envelope leaves: measured with the longest next, truncated
    // and omitted a page of this read can carry, so the whole page fits max_tokens
    let all = read.entries.len();
    let mut envelope = out.clone();
    envelope["truncated"] = json!(true);
    envelope["omitted"] = json!(all);
    envelope["next"] = json!(format!("{token}:{all}"));
    // ab2: a page's as-built metadata counts against its budget, entry by entry
    if read.as_built.iter().any(Option::is_some) {
        envelope["as_built"] = json!({});
    }
    if read.as_built_warnings.iter().any(Option::is_some) && envelope.get("warnings").is_none() {
        envelope["warnings"] = json!([]);
    }
    let envelope_bytes = serde_json::to_string(&envelope).map_or(0, |e| e.len());
    let meta: Vec<usize> = (0..all).map(|i| read.meta_bytes(i)).collect();
    let room = (max * 4).saturating_sub(envelope_bytes).max(1);
    let mut end = page_end(&read.entries, &meta, from, read.sep, room);
    let mut closed = None;
    if from == 0
        && end == all
        && let Some(ends) = read.marks.as_ref().filter(|ends| !ends.is_empty())
    {
        let mut entries = read.entries.clone();
        for (&i, mark) in ends {
            entries[i].push_str(mark);
        }
        // the marks count: when they no longer fit, this is the first page of a paged read
        end = page_end(&entries, &meta, from, read.sep, room);
        closed = (end == all).then_some(entries);
    }
    let shown = closed.as_ref().unwrap_or(&read.entries);
    out["text"] = json!(shown[from..end].join(read.sep));
    // ab2: the as-built status of the content blocks this page shows, and their warnings
    let statuses: serde_json::Map<String, Value> = (from..end)
        .filter_map(|i| {
            let s = read.as_built[i].as_ref()?;
            Some((read.ids[i].to_string(), json!(s)))
        })
        .collect();
    if !statuses.is_empty() {
        out["as_built"] = Value::Object(statuses);
    }
    let warned: Vec<Value> = (from..end)
        .filter_map(|i| read.as_built_warnings[i].clone())
        .take(crate::as_built::MAX_AS_BUILT_WARNINGS)
        .collect();
    if !warned.is_empty() {
        let mut all_warnings = out["warnings"].as_array().cloned().unwrap_or_default();
        all_warnings.extend(warned);
        out["warnings"] = json!(all_warnings);
    }
    if end < read.entries.len() {
        out["truncated"] = json!(true);
        out["omitted"] = json!(read.entries.len() - end);
        out["next"] = json!(format!("{token}:{end}"));
    }
    // one block larger than the whole budget is shown alone and cut as budget cuts text; cut
    // names the block and the bytes it lost (omitted always counts entries)
    if end == from + 1
        && tokens_of(&out) > max
        && let Some(obj) = out.as_object_mut()
    {
        let id = read.ids[from].to_string();
        cut_text(obj, "text", max, |o, n| {
            o.insert("cut".into(), json!({"id": id, "omitted_bytes": n}));
            if read.marks.is_some() {
                let text = o["text"].as_str().unwrap_or_default();
                let gap = if text.is_empty() { "" } else { "\n\n" };
                let text = format!("{text}{gap}{}", markdown::cut_mark(&id));
                o.insert("text".into(), json!(text));
            }
        });
    }
    out
}

/// Whether any line of a block's markdown is kept. A code block's body lines are matched
/// elsewhere (`code_lines`), so only its id line, blank line and opening fence (with the
/// language) are scanned here.
fn markdown_hit(md: &str, b: &rdy_model::Block, keeps: &impl Fn(&str) -> bool) -> bool {
    let n = if b.block_type == "code" {
        3
    } else {
        usize::MAX
    };
    md.lines().take(n).any(keeps)
}

/// The entries of a read as `q` gives it, on the state the engine publishes now.
pub fn read_entries(
    st_: &ReadState,
    id: &str,
    view: &str,
    scope: &Option<String>,
    format: &str,
    pattern: Option<&str>,
) -> Result<ReadEntries, RdyError> {
    let pattern = pattern.map(Pattern::parse).transpose()?;
    // repo links: `<alias>:<id>` reads a block cited from a linked project, read-only
    if let Some(cited) = rdy_model::reference::foreign_ref(id.trim()) {
        return crate::links::read_cited(st_, &cited, view, scope, format, pattern.as_ref());
    }
    // D-FP6Y1: `<id>@<content hash>` reads that stored block alone; an exact tag name, a suffix
    // that is not hex and an unpinned id go on to the tag and scoped reads
    if let Some(sc) = resolve_stored_content(st_, id, scope.as_deref())? {
        // stage-1 coverage (D-DAXES): the stored version it reads, in the tree the read shows
        crate::instruction_coverage::note_stored(st_, &sc.block, || stored_tree(&sc));
        return stored_content_entries(&sc, format, pattern.as_ref());
    }
    let (target, slug) = crate::section::split_address(id)?;
    let (scope, id) = read_target(view, st_, target, scope)?;
    entries_in(st_, scope, id, slug, format, pattern)
}

/// [`read_entries`] on a scope the caller resolved itself, such as a landing that D-Y32MN's reach
/// finds. An `id@version` pins its own scope, so a pinned id is refused as [`read_target`]
/// refuses a pin that differs from the scope, with [`rdy_model::reference::PIN_CLASH_FIX`].
pub fn read_entries_at(
    st_: &ReadState,
    id: &str,
    scope: &Scope,
    format: &str,
    pattern: Option<&str>,
) -> Result<ReadEntries, RdyError> {
    let pattern = pattern.map(Pattern::parse).transpose()?;
    if let Some(cited) = rdy_model::reference::foreign_ref(id.trim()) {
        return crate::links::read_cited_in(st_, &cited, scope, format, pattern.as_ref());
    }
    let (target, slug) = crate::section::split_address(id)?;
    let t = rdy_model::reference::parse_target(target)
        .map_err(|m| RdyError::new(E_BAD_INPUT, m, rdy_model::reference::BAD_REF_FIX))?;
    if t.version.is_some() {
        // a resolved scope is never the pin's `tag:<version>`, so the pin always clashes
        let clash = t
            .scope_text(Some(""))
            .expect_err("a pin differs from an empty scope");
        return Err(RdyError::new(
            E_BAD_INPUT,
            clash,
            rdy_model::reference::PIN_CLASH_FIX,
        ));
    }
    let id = st_.resolve_id(scope, &t.id)?;
    entries_in(st_, scope.clone(), id, slug, format, pattern)
}

/// The entries of a read of block `id` (or its section `slug`) on the resolved `scope`.
fn entries_in(
    st_: &ReadState,
    scope: Scope,
    id: BlockId,
    slug: Option<&str>,
    format: &str,
    pattern: Option<Pattern>,
) -> Result<ReadEntries, RdyError> {
    let suspects: std::collections::BTreeSet<BlockId> = st_
        .suspect_details(&scope)?
        .into_iter()
        .map(|s| s.block)
        .collect();
    // the scope's recorded conflicts by block, for the marker on each conflicted block's line
    let conflicts: std::collections::BTreeMap<BlockId, String> = st_
        .conflicts(&scope)?
        .iter()
        .map(|c| (c.block.clone(), c.id.short()))
        .collect();
    let m = st_.materialized(&scope)?;
    let g = st_.graph(&scope)?;
    let mut root = m.get(&id).ok_or_else(|| {
        RdyError::new(
            E_UNKNOWN_BLOCK,
            format!("no block {id}"),
            st_.missing_block_fix(&scope, &id, "list docs with rdy_overview"),
        )
    })?;
    if let Some(slug) = slug {
        let section = crate::section::section_by_slug(&m, root, slug)?;
        root = m
            .get(&section)
            .expect("section_by_slug returns a block of m");
        // stage-1 coverage (D-DAXES): a `<doc>#<slug>` read addresses its section too
        crate::instruction_coverage::note_resolved(&scope, &section);
    }
    if !["compact", "markdown", "yaml"].contains(&format) {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("unknown format {format:?}"),
            "use compact, markdown or yaml",
        ));
    }
    // compact lines mark the justification of the change that last wrote each block; a damaged
    // producer index (status and fsck report it) costs the markers and a warning, not the read
    let mut warnings = vec![];
    let justified: std::collections::BTreeMap<BlockId, String> = if format == "compact" {
        let mut ids = vec![];
        let mut walk = vec![root];
        while let Some(b) = walk.pop() {
            ids.push(b.id.clone());
            walk.extend(m.children(Some(&b.id)));
        }
        match st_.last_changes(&scope, &ids) {
            Ok(last) => last
                .into_iter()
                .filter_map(|(id, e)| e.justification.map(|j| (id, j.label())))
                .collect(),
            Err(e) => {
                warnings.push(json!({"code": e.code, "message": e.message, "fix": e.fix}));
                Default::default()
            }
        }
    } else {
        Default::default()
    };
    // a history still arriving leaves out the markers behind its frontier, said once, last
    if format == "compact"
        && let Some(w) = st_.history_warning()?
    {
        warnings.push(json!({"code": w.code, "message": w.message, "fix": w.fix}));
    }
    // a /regex/ read is refused, before any regex runs, when the text it would match exceeds
    // READ_REGEX_HAYSTACK_MAX. A first pass counts every candidate line (no short-circuit) and
    // matches nothing; the second pass matches.
    let is_regex = matches!(pattern, Some(Pattern::Regex(_)));
    let haystack = std::cell::Cell::new(0usize);
    let marked = format == "markdown";
    // only an unfiltered read that holds a doc from its title closes it
    let whole_docs =
        slug.is_none() && pattern.is_none() && m.doc_of(&root.id).is_none_or(|d| d.id == root.id);
    let walk = |counting: bool| {
        let keeps = |line: &str| {
            let Some(p) = pattern.as_ref() else {
                return true;
            };
            if counting {
                haystack.set(haystack.get().saturating_add(line.len() + 1));
                return false;
            }
            p.matches(line)
        };
        let (mut entries, mut ids) = (vec![], vec![]);
        let mut doc_ends = std::collections::BTreeMap::new();
        let mut stack = vec![(root, 0usize)];
        while let Some((b, depth)) = stack.pop() {
            let status = g.status(&b.id).map(|s| {
                serde_json::to_value(s)
                    .ok()
                    .and_then(|v| v["status"].as_str().map(String::from))
                    .unwrap_or_default()
            });
            // a source read: a stub of removed content reads as its id and the neutral source
            // stub, `Content removed.` and then the line that names its redaction (rdx6, rdx12),
            // before any type's own formatter (which reads fields a stub does not have)
            let markdown = || {
                if b.is_redacted() {
                    return format!("`{}` {}", b.id, crate::source_body(b));
                }
                markdown::block_markdown(b, &m, markdown::doc_depth(&m, b), status.as_deref())
            };
            let entry = match format {
                "yaml" | "markdown" => {
                    let text = if format == "yaml" {
                        block_to_yaml(b)
                    } else {
                        markdown()
                    };
                    (pattern.is_none() || text.lines().any(keeps)).then_some(text)
                }
                _ => {
                    let pad = "  ".repeat(depth);
                    // the pattern sees the head without its indent, as it sees a code line
                    let mut head = format!("{} {}: {}", b.id, b.block_type, compact_summary(b));
                    if suspects.contains(&b.id) {
                        head.push_str(" [suspect]");
                    }
                    if let Some(c) = conflicts.get(&b.id) {
                        head.push_str(&format!(" [conflict {c}]"));
                    }
                    if let Some(s) = &status {
                        head.push_str(&format!(" [{s}]"));
                    }
                    if let Some(j) = justified.get(&b.id) {
                        head.push_str(&format!(" [{j}]"));
                    }
                    // a pattern matches the head line, a code line's own text, or any line of the
                    // block's whole text (as markdown gives it: a prose body past its first sentence,
                    // table rows, diagram source); a kept code block shows only the lines that match.
                    // A code block's lines are matched once, so markdown does not repeat them.
                    let body = code_lines(b);
                    let matching: Vec<&String> = body.iter().filter(|l| keeps(l)).collect();
                    let hit = pattern.is_none()
                        || keeps(&head)
                        || !matching.is_empty()
                        || markdown_hit(&markdown(), b, &keeps);
                    hit.then(|| {
                        let shown: Vec<&String> = if pattern.is_some() {
                            matching
                        } else {
                            body.iter().collect()
                        };
                        let mut lines = vec![format!("{pad}{head}")];
                        for l in shown {
                            lines.push(if l.is_empty() {
                                format!("{pad}  |")
                            } else {
                                format!("{pad}  | {l}")
                            });
                        }
                        lines.join("\n")
                    })
                }
            };
            for c in m.children(Some(&b.id)).into_iter().rev() {
                stack.push((c, depth + 1));
            }
            if let Some(mut e) = entry {
                if marked && !counting {
                    // the block on top of the stack is the next one of the read
                    let next = stack.last().map(|&(n, _)| n);
                    if whole_docs
                        && let Some(mark) = markdown::doc_end_mark(&m, st_.pack(), b, next)
                    {
                        doc_ends.insert(entries.len(), mark);
                    }
                    let marks = markdown::end_marks(&m, b, &e, next);
                    e.push_str(&marks);
                }
                entries.push(e);
                ids.push(b.id.clone());
            }
        }
        (entries, ids, doc_ends)
    };
    if is_regex {
        walk(true);
        if haystack.get() > READ_REGEX_HAYSTACK_MAX {
            return Err(RdyError::new(
                E_LIMIT,
                format!(
                    "the read is too large to match a regex against ({} bytes; the limit is 4 MiB)",
                    haystack.get()
                ),
                "narrow the read with #section, or use a plain-text pattern",
            ));
        }
    }
    let (entries, ids, doc_ends) = walk(false);
    // ab2: each entry's as-built status and its override warning, from the one warning function
    let statuses: std::collections::BTreeMap<BlockId, crate::as_built::AsBuilt> =
        st_.as_built(&scope, &ids)?.into_iter().collect();
    let mut as_built = Vec::with_capacity(ids.len());
    let mut as_built_warnings = Vec::with_capacity(ids.len());
    for id in &ids {
        let status = statuses.get(id).cloned();
        let warning = match &status {
            Some(s) => st_
                .as_built_warnings(&scope, &[(id.clone(), s.clone())])?
                .pop()
                .map(|w| {
                    json!({"code": w.code, "block": id.to_string(), "message": w.message, "fix": w.fix})
                }),
            None => None,
        };
        as_built.push(status);
        as_built_warnings.push(warning);
    }
    let sep = match format {
        "yaml" => "---\n",
        "markdown" => "\n\n",
        _ => "\n",
    };
    Ok(ReadEntries {
        conflict: st_.conflict_info(&scope, &root.id)?.map(|c| json!(c)),
        root: root.id.clone(),
        format: format.to_string(),
        matched: pattern.as_ref().map(|_| entries.len()),
        entries,
        ids,
        sep,
        warnings,
        as_built,
        as_built_warnings,
        marks: marked.then_some(doc_ends),
    })
}

/// pshow1: a proposal version reads as its own compact text and the structured `proposal`.
pub fn read_proposal(
    st_: &ReadState,
    id: &str,
    format: Option<&str>,
    max_tokens: Option<usize>,
) -> Result<Value, RdyError> {
    if let Some(f) = format
        && f != "compact"
    {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("a proposal version reads as compact only, not {f:?}"),
            "omit format, or pass \"compact\"",
        ));
    }
    let show = st_.proposal_show(id)?;
    let v = serde_json::to_value(&show).map_err(|e| {
        RdyError::new(
            E_INTERNAL,
            format!("a proposal did not serialize: {e}"),
            "report this as a bug in rdy",
        )
    })?;
    Ok(budget(
        json!({"id": show.r#ref, "format": "compact", "text": proposal_text(&v), "proposal": v}),
        max_tokens,
    ))
}

pub fn budget(v: Value, max_tokens: Option<usize>) -> Value {
    let max = max_tokens.unwrap_or(4000);
    if tokens_of(&v) <= max {
        return v;
    }
    let mut v = match v {
        Value::Array(a) => json!({ "items": a }),
        other => other,
    };
    let Some(obj) = v.as_object_mut() else {
        return v;
    };
    let key = obj
        .iter()
        .filter_map(|(k, x)| {
            x.as_array().map(|a| {
                (
                    serde_json::to_string(a).map(|s| s.len()).unwrap_or(0),
                    k.clone(),
                )
            })
        })
        .max()
        .map(|(_, k)| k);
    let Some(key) = key else {
        // no list to shorten: cut the longest string instead (e.g. rdy_read's text)
        let longest = obj
            .iter()
            .filter_map(|(k, x)| x.as_str().map(|s| (s.len(), k.clone())))
            .max()
            .map(|(_, k)| k);
        if let Some(k) = longest {
            cut_text(obj, &k, max, |o, n| {
                o.insert("omitted".into(), json!(n));
            });
        }
        return v;
    };
    let full = obj[&key].as_array().cloned().unwrap_or_default();
    let (mut lo, mut hi) = (0usize, full.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        obj.insert(key.clone(), Value::Array(full[..mid].to_vec()));
        obj.insert("truncated".into(), json!(true));
        obj.insert("omitted".into(), json!(full.len() - mid));
        if tokens_of(&Value::Object(obj.clone())) <= max {
            lo = mid
        } else {
            hi = mid - 1
        }
    }
    obj.insert(key, Value::Array(full[..lo].to_vec()));
    obj.insert("truncated".into(), json!(true));
    obj.insert("omitted".into(), json!(full.len() - lo));
    v
}

/// What `rdy_overview` says of the process that asks it. A library read has no session and no
/// daemon: with the default, `session` and `open_report` are left out and `daemon` is null.
#[derive(Clone, Debug, Default)]
pub struct OverviewHost {
    /// The session's actor and view.
    pub session: Option<(String, String)>,
    /// `rdy <version> build <build>` of the daemon that serves the call.
    pub daemon: Option<String>,
    /// What opening the store did ([`crate::engine::open_report_json`]).
    pub open_report: Option<Value>,
    /// The facts of MCP over HTTP at the daemon.
    pub mcp_http: Option<Value>,
    /// The tokens of what the host adds to the reply after it: whole, and outside the fit.
    pub outside_tokens: usize,
}

fn depth_of(nodes: &[TreeNode]) -> usize {
    nodes
        .iter()
        .map(|n| 1 + depth_of(&n.children))
        .max()
        .unwrap_or(0)
}

fn count_nodes(ns: &[TreeNode]) -> usize {
    ns.iter()
        .map(|n| 1 + n.collapsed + count_nodes(&n.children))
        .sum()
}

/// Replaces the children of every node `level` levels down with a count.
fn collapse_at(nodes: &mut [TreeNode], level: usize) {
    for n in nodes {
        if level == 0 {
            if !n.children.is_empty() {
                n.collapsed += count_nodes(&n.children);
                n.children.clear();
            }
        } else {
            collapse_at(&mut n.children, level - 1);
        }
    }
}

/// Collapses the deepest levels first until the tree fits in `max_tokens` (or only roots remain).
fn fit_tree(mut nodes: Vec<TreeNode>, max_tokens: usize) -> Vec<TreeNode> {
    let size = |n: &Vec<TreeNode>| serde_json::to_string(n).map(|s| s.len() / 4).unwrap_or(0);
    let mut depth = depth_of(&nodes);
    while depth > 1 && size(&nodes) > max_tokens {
        depth -= 1;
        collapse_at(&mut nodes, depth - 1);
    }
    nodes
}

/// The sync state of every remote that has some, for `rdy status` and the overview: what was
/// fetched and applied, a held landing request, a write that has no reply yet, an upload that
/// was not sent, and the landings and view ops not sent. `None` when no remote has state.
pub fn sync_status(read: &ReadState) -> Result<Option<Value>, RdyError> {
    let reader = read.reader();
    let remotes = reader.sync_remotes()?;
    if remotes.is_empty() {
        return Ok(None);
    }
    let hex = |h: &Option<rdy_model::Hash>| h.map(|h| h.to_string());
    let mut rows = Vec::new();
    for name in remotes {
        let canon = reader.sync_canon(&name)?;
        let (unsent, held_count, views_unsent) = match reader.sync_unsent(&name)? {
            Some(u) => u.counts(),
            None => (0, 0, Default::default()),
        };
        let views: Vec<Value> = reader
            .sync_views(&name)?
            .into_iter()
            .map(|(view, v)| {
                json!({
                    "view": view,
                    "fetched": hex(&v.fetched),
                    "applied": hex(&v.applied),
                    "unsent": views_unsent.get(&view).copied().unwrap_or(0),
                })
            })
            .collect();
        rows.push(json!({
            "remote": name,
            "fetched": canon.as_ref().and_then(|c| hex(&c.fetched)),
            "applied": canon.as_ref().and_then(|c| hex(&c.applied)),
            "held": canon.as_ref().and_then(|c| c.held.as_ref()).map(|h| json!({
                "head": h.head.to_string(), "request": h.request, "push": h.push,
            })),
            "pending": reader.sync_pending(&name)?.map(|p| json!({
                "push": p.push,
                "kind": if p.kind == KIND_VIEW { "view" } else { "canon" },
                "view": p.view,
                "head": p.head.to_string(),
            })),
            "upload": reader.sync_upload(&name)?.map(|u| json!({
                "push": u.push,
                "kind": if u.kind == KIND_VIEW { "view" } else { "canon" },
                "view": u.view,
            })),
            "unsent": unsent,
            "held_landings": held_count,
            "views": views,
        }));
    }
    Ok(Some(Value::Array(rows)))
}

/// The deepest tree an overview may open: the deepest a folder may nest.
pub const OVERVIEW_MAX_DEPTH: u32 = rdy_model::tree::MAX_FOLDER_DEPTH as u32;

/// Which part of the tree an overview opens. The default is the whole tree, which the CLI's
/// status and a library read keep; a host that bounds the tree names a depth (D-S033V).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverviewTree<'a> {
    /// A folder or doc to open the tree at: an id, key or path. None opens it at the top.
    pub path: Option<&'a str>,
    /// How many levels of the tree to return, 1 ([`OVERVIEW_MAX_DEPTH`] at most): 1 is the
    /// level of the root alone. None returns every level.
    pub depth: Option<u32>,
}

/// Refuses a tree depth outside `1..=`[`OVERVIEW_MAX_DEPTH`].
pub fn check_overview_depth(depth: Option<u32>) -> Result<(), RdyError> {
    match depth {
        Some(n) if !(1..=OVERVIEW_MAX_DEPTH).contains(&n) => Err(RdyError::new(
            E_BAD_INPUT,
            format!("depth must be 1 to {OVERVIEW_MAX_DEPTH}, not {n}"),
            format!("pass depth from 1 (the top level only) to {OVERVIEW_MAX_DEPTH}"),
        )),
        _ => Ok(()),
    }
}

/// The root an overview opens its tree at, found in `scope` before anything is built: the full
/// path of the folder or doc `tree.path` names (None for the top), and the levels below it as
/// [`ReadState::tree`] counts them. A path that names no block is `E_UNKNOWN_BLOCK`; one that
/// names a block that is neither a folder nor a doc is `E_BAD_INPUT`.
fn overview_root(
    st_: &ReadState,
    scope: &Scope,
    tree: &OverviewTree<'_>,
) -> Result<(Option<String>, Option<u32>), RdyError> {
    check_overview_depth(tree.depth)?;
    let levels = tree.depth.map(|d| d - 1);
    let Some(text) = tree.path else {
        return Ok((None, levels));
    };
    if text.trim().is_empty() {
        return Err(RdyError::new(
            E_BAD_INPUT,
            "path is empty",
            "pass a folder or doc: an id, key or path, or leave path out for the top",
        ));
    }
    let id = st_.resolve_id(scope, text)?;
    let block = st_.block(scope, &id)?;
    if !rdy_model::tree::is_tree_type(&block.block_type) {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("path names a {}, not a folder or doc", block.block_type),
            "pass a folder or doc: an id, key or path",
        ));
    }
    Ok((st_.path_of(scope, &id)?, levels))
}

/// The reply of `rdy_overview` on `scope` as a read call names it ([`scope_of`], with `view` the
/// session view).
pub fn overview_reply(
    read: &ReadState,
    view: &str,
    scope: &Option<String>,
    max_tokens: Option<usize>,
    host: &OverviewHost,
) -> Result<Value, RdyError> {
    overview_reply_in(
        read,
        view,
        scope,
        max_tokens,
        host,
        &OverviewTree::default(),
    )
}

/// [`overview_reply`] with the part of the tree to open.
pub fn overview_reply_in(
    read: &ReadState,
    view: &str,
    scope: &Option<String>,
    max_tokens: Option<usize>,
    host: &OverviewHost,
    tree: &OverviewTree<'_>,
) -> Result<Value, RdyError> {
    let scope = scope_of(view, read, scope)?;
    overview_reply_at_in(read, &scope, max_tokens, host, tree)
}

/// [`overview_reply`] on a scope the caller resolved itself.
pub fn overview_reply_at(
    st_: &ReadState,
    scope: &Scope,
    max_tokens: Option<usize>,
    host: &OverviewHost,
) -> Result<Value, RdyError> {
    overview_reply_at_in(st_, scope, max_tokens, host, &OverviewTree::default())
}

/// [`overview_reply_at`] with the part of the tree to open: the depth and the root are checked
/// in `scope` first, the fixed parts and their reserve are counted next, and the tree is walked
/// last, to what the reserve leaves.
pub fn overview_reply_at_in(
    st_: &ReadState,
    scope: &Scope,
    max_tokens: Option<usize>,
    host: &OverviewHost,
    open: &OverviewTree<'_>,
) -> Result<Value, RdyError> {
    let (root, levels) = overview_root(st_, scope, open)?;
    let position = st_.version_position(scope)?;
    let max = max_tokens.unwrap_or(4000);
    // cc6 (FW-H7): coverage is for the current state only; at a past landing or in a proposal
    // version (ls8) the overview leaves it out, as briefings, search hits and fact sheets do
    let past = st_.coverage_left_out(scope);
    // cc15 (FW-CH3a): the score, its dimensions, the issue count and the kinds, from the
    // memoised summary; the pages, areas and issues are `rdy_coverage`'s. A coverage read error
    // never fails the overview: `coverage_error` says why the coverage is left out.
    let (coverage, coverage_error) = if past {
        (None, None)
    } else {
        let cov_scope = st_.coverage_scope(scope)?;
        match st_.coverage_summary(&cov_scope) {
            Ok(s) => (Some(json!(&*s)), None),
            Err(e) => (None, Some(json!(crate::coverage::coverage_error_text(&e)))),
        }
    };
    // a carried removal this store does not repeat is part of the current store, whatever the
    // content scope: its serialized size is reserved first and no part of it is dropped
    let carried = st_.carried_warnings()?;
    let carried_json = (!carried.is_empty()).then(|| json!(carried));
    let carried_tokens = carried_json.as_ref().map_or(0, tokens_of);
    // the sync state of each remote and the uncovered-removal warnings (D-3RSCW, D-47HVF): local
    // facts of the current store, whole and outside the fit, as the carried warnings are
    let sync_json = sync_status(st_)?;
    let uncovered = st_.uncovered_warnings()?;
    let uncovered_json = (!uncovered.is_empty()).then(|| json!(uncovered));
    let sync_tokens =
        sync_json.as_ref().map_or(0, tokens_of) + uncovered_json.as_ref().map_or(0, tokens_of);
    // what the host adds after the reply is whole and outside the fit, as the carried ones
    let outside_tokens = host.outside_tokens;
    // MCP over HTTP: the setting, the endpoint while it serves, and what it does now (never the
    // token). Its serialized cost is reserved with the other fixed parts, against the effective
    // budget: the default counts when the call gives none.
    let mcp_http = host.mcp_http.clone();
    let mcp_http_tokens = mcp_http.as_ref().map_or(0, tokens_of);
    if carried_tokens > 0 && carried_tokens + 300 > max {
        return Err(RdyError::new(
            E_REDACTION_BUDGET,
            REDACTION_BUDGET_MESSAGE,
            crate::carried_warning::CARRIED_WARNING_BUDGET_FIX,
        ));
    }
    // the tree gets what the fixed parts (coverage included) leave
    let reserve = 300
        + sync_tokens
        + carried_tokens
        + outside_tokens
        + host.daemon.as_ref().map_or(0, |d| d.len().div_ceil(4))
        + mcp_http_tokens
        + coverage.as_ref().map_or(0, tokens_of)
        + coverage_error.as_ref().map_or(0, tokens_of);
    let tree = fit_tree(
        st_.tree(scope, root.as_deref(), levels)?,
        max.saturating_sub(reserve),
    );
    let views: Vec<Value> = st_
        .views_with_changes()
        .into_iter()
        .map(|(name, n)| json!({"name": name, "changes": n}))
        .collect();
    let landings = st_.landings()?.len();
    // ec10 (D-KQ4CA): the repo id, and the origin of a clone or a fork, as `rdy status` shows them
    let mut project = json!({"name": st_.project_name(), "description": st_.project_description()});
    if let Some(p) = project.as_object_mut() {
        p.extend(crate::repo::repo_json(st_)?);
    }
    let mut out = json!({
        "pack": st_.pack().name, "daemon": host.daemon,
        "project": project,
        "canon": {"landings": landings},
        "views": views, "tree": tree, "version_position": position,
    });
    if let Some((actor, view)) = &host.session {
        out["session"] = json!({"actor": actor, "view": view});
    }
    if let Some(r) = &host.open_report {
        out["open_report"] = r.clone();
    }
    if let Some(h) = mcp_http {
        out["mcp_http"] = h;
    }
    if let Some(c) = coverage {
        out["coverage"] = c;
    }
    if let Some(e) = coverage_error {
        out["coverage_error"] = e;
    }
    // malt1: a session in a member view of an open set sees the set and its other members
    if let Some((_, view)) = &host.session
        && let Some((stable, version, set)) = st_.alt_of_view(view)?
    {
        let info = st_.alt_info(stable, version, &set)?;
        out["alternatives"] = json!({
            "set": info.id,
            "title": info.title,
            "question": info.question,
            "members": info.members.iter().map(|m| json!({
                "label": m.label, "view": m.view, "owner": m.owner,
                "changes": m.changes, "mine": m.view == *view,
            })).collect::<Vec<_>>(),
        });
    }
    // repo links: the live links with their state and the pins behind; left out when the project
    // has none. A read error never fails the overview. rdy_links has the whole reading.
    if !past
        && let Ok(list) = st_.links()
        && (!list.links.is_empty() || !list.unlinked.is_empty())
    {
        out["links"] = json!({
            "links": list.links.iter().map(|l| json!({
                "alias": l.alias, "state": l.state, "pins_behind": l.pins_behind,
            })).collect::<Vec<_>>(),
            "unlinked": list.unlinked.len(),
        });
    }
    // the rest of the reply fits what the warnings leave; the warnings are added whole
    let mut out = budget(
        out,
        Some(max.saturating_sub(carried_tokens + sync_tokens + outside_tokens)),
    );
    if let Some(w) = carried_json {
        out["redaction_warnings"] = w;
    }
    if let Some(sync) = sync_json {
        out["sync"] = sync;
    }
    if let Some(w) = uncovered_json {
        out["uncovered_warnings"] = w;
    }
    Ok(out)
}

/// A reply and its cursor apart: the host that keeps reads adds `next`, and a host that cannot
/// continue a read leaves it out.
#[derive(Clone, Debug, PartialEq)]
pub struct Paged {
    /// The reply without `next`.
    pub reply: Value,
    pub next: Option<String>,
}

/// What `rdy_query` takes, less its scope.
#[derive(Clone, Copy, Debug, Default)]
pub struct QueryInput<'a> {
    /// The filter expression.
    pub filter: &'a str,
    /// `next` from the previous page.
    pub page: Option<&'a str>,
    pub max_tokens: Option<usize>,
}

/// The reply of `rdy_query` on `scope` as a read call names it ([`scope_of`], with `view` the
/// session view, the scope when none is named).
pub fn query_reply(
    read: &ReadState,
    view: &str,
    scope: &Option<String>,
    input: &QueryInput<'_>,
) -> Result<Paged, RdyError> {
    let resolved = scope_of(view, read, scope)?;
    query_reply_at(read, &resolved, scope.as_deref().unwrap_or(view), input)
}

/// [`query_reply`] on a scope the caller resolved itself; `scope_text` is the text it resolved,
/// which the page cursor is bound to.
pub fn query_reply_at(
    st_: &ReadState,
    scope: &Scope,
    scope_text: &str,
    input: &QueryInput<'_>,
) -> Result<Paged, RdyError> {
    let mut reply = st_.query_page(
        scope,
        scope_text,
        input.filter,
        input.page,
        input.max_tokens.unwrap_or(QUERY_DEFAULT_TOKENS),
    )?;
    let next = reply.next.take();
    Ok(Paged {
        reply: serde_json::to_value(reply).expect("query json"),
        next,
    })
}

/// The reply of `rdy_tags`: every version the state holds, oldest first, and the current one.
/// `rdy_tags` takes no scope; a host that names one has it resolved, and the versions are the
/// same at every scope.
pub fn tags_reply(read: &ReadState, scope: &Option<String>) -> Result<Value, RdyError> {
    if scope.is_some() {
        scope_of("canon", read, scope)?;
    }
    let versions = read.versions()?;
    let current = versions.last().map(|v| v.name.clone());
    Ok(json!({"versions": versions, "current": current}))
}

/// What `rdy_log` takes, less its scope.
#[derive(Clone, Copy, Debug, Default)]
pub struct LogInput<'a> {
    /// Only landings after this one.
    pub since: Option<&'a str>,
    /// At most this many landings.
    pub limit: Option<usize>,
    pub max_tokens: Option<usize>,
    /// Read this landing's row and its change list.
    pub landing: Option<&'a str>,
    /// With `landing`: `next` from the previous page.
    pub page: Option<&'a str>,
    /// Refused here: a verified log reads the project's configured trust file, so the host that
    /// has one answers it (`signing_read::verified_log`).
    pub verify: bool,
}

/// The reply of `rdy_log` on `scope` as a read call names it; None is canon's history as the
/// state holds it, which is what `rdy_log` reads. The reply of one landing has its cursor at
/// `diff.next` in `rdy_log`; here it is [`Paged::next`].
pub fn log_reply(
    read: &ReadState,
    scope: &Option<String>,
    input: &LogInput<'_>,
) -> Result<Paged, RdyError> {
    let resolved = match scope {
        None => Scope::Canon,
        Some(_) => scope_of("canon", read, scope)?,
    };
    log_reply_at(read, &resolved, input)
}

/// [`log_reply`] on a scope the caller resolved itself: canon, or one landing. The log lists the
/// chain that ends at the scope's landing, newest first, and `since` and `landing` name landings
/// of that chain.
pub fn log_reply_at(
    read: &ReadState,
    scope: &Scope,
    input: &LogInput<'_>,
) -> Result<Paged, RdyError> {
    match scope {
        Scope::Canon => log_of(read, input),
        Scope::At(h) if read.canon_head() == Some(*h) => log_of(read, input),
        Scope::At(h) => {
            read.ensure_current_epoch()?;
            let chain = state_ending_at(read, *h);
            if input.landing.is_none() {
                check_since_in_chain(&chain, input.since)?;
            }
            let out = log_of(&chain, input)?;
            read.ensure_current_epoch()?;
            Ok(out)
        }
        _ => Err(RdyError::new(
            E_BAD_INPUT,
            "the log lists the landings that end at canon or at one landing",
            "use canon, tag:<version> or landing:<id>",
        )),
    }
}

/// The state whose canon ends at landing `h`: it reads records only, and is never published.
fn state_ending_at(read: &ReadState, h: Hash) -> ReadState {
    read.candidate_state(Some(h), "", &[], &CheckInputs::of_state(read))
}

/// A `since` tag off the chain a scope ends is refused as a landing id off it is: the walk would
/// never meet it, and would list the whole chain as the landings after it.
fn check_since_in_chain(chain: &ReadState, since: Option<&str>) -> Result<(), RdyError> {
    if let Some(text) = since
        && text.starts_with("tag:")
        && let Scope::At(h) = chain.resolve_scope(text)?
    {
        let ids: Vec<Hash> = chain.landings()?.into_iter().map(|(h, _)| h).collect();
        crate::version::match_prefix(&ids, &h.to_string())?;
    }
    Ok(())
}

/// The log of the state's canon.
fn log_of(st_: &ReadState, input: &LogInput<'_>) -> Result<Paged, RdyError> {
    if let Some(text) = input.landing {
        return landing_log(st_, text, input);
    }
    if input.page.is_some() {
        return Err(RdyError::new(
            E_BAD_INPUT,
            "page continues one landing's change list",
            "pass landing with page",
        ));
    }
    if input.verify {
        return Err(RdyError::new(
            E_BAD_INPUT,
            "verify reads the project's configured trust file: this read has none",
            "omit verify",
        ));
    }
    let rows = serde_json::to_value(st_.log_page(input.since, input.limit)?).map_err(|e| {
        RdyError::new(
            E_INTERNAL,
            format!("the log did not serialize: {e}"),
            "report this as a bug in rdy",
        )
    })?;
    // the log stops at an incomplete history's frontier and says so once
    let rows = match st_.history_warning()? {
        Some(w) => json!({
            "items": rows,
            "warnings": [{"code": w.code, "message": w.message, "fix": w.fix}],
        }),
        None => rows,
    };
    Ok(Paged {
        reply: budget(rows, input.max_tokens),
        next: None,
    })
}

/// `rdy_log {landing}` (O15): one landing's row and its compact change list. The row is never cut;
/// the engine fits the whole reply to `max_tokens` (default 4,000).
fn landing_log(st_: &ReadState, text: &str, input: &LogInput<'_>) -> Result<Paged, RdyError> {
    if input.since.is_some() || input.limit.is_some() || input.verify {
        return Err(RdyError::new(
            E_BAD_INPUT,
            "landing takes no since, limit or verify",
            "drop since, limit and verify, or drop landing to page the log",
        ));
    }
    let id = if text.starts_with("tag:") {
        match st_.resolve_scope(text)? {
            Scope::At(h) => h,
            _ => {
                return Err(RdyError::new(
                    E_INTERNAL,
                    format!("{text:?} did not resolve to a landing"),
                    "report this as a bug in rdy",
                ));
            }
        }
    } else {
        st_.resolve_landing(text.strip_prefix("landing:").unwrap_or(text))?
    };
    let mut shown = st_.landing_show(
        &id,
        input.page,
        Some(input.max_tokens.unwrap_or(DIFF_DEFAULT_TOKENS)),
    )?;
    let next = shown.diff.next.take();
    let reply = serde_json::to_value(shown).map_err(|e| {
        RdyError::new(
            E_INTERNAL,
            format!("the landing did not serialize: {e}"),
            "report this as a bug in rdy",
        )
    })?;
    Ok(Paged { reply, next })
}

/// msrch1: the reply of `rdy_search` on `scope`: one page of hits, and with `brief` a briefing over
/// the page's hits and the blocks of the entity sheets, registered in `brief`. The search budget
/// is the caller's `max_tokens`, halved with the briefing when there is one.
pub fn search_reply(
    st_: &ReadState,
    scope: &Scope,
    query: &SearchQuery,
    page: Option<&str>,
    max_tokens: Option<usize>,
    brief: Option<&BriefRegistry>,
) -> Result<Value, RdyError> {
    search_input_reply(
        st_,
        scope,
        &SearchInput::from(query.clone()),
        page,
        max_tokens,
        brief,
    )
}

/// vxs7 (D-76Y9H): [`search_reply`] of any source: a query, `like` or `like_text`. Every mode
/// shares the token budget and the briefing of the page's hits.
pub fn search_input_reply(
    st_: &ReadState,
    scope: &Scope,
    input: &SearchInput,
    page: Option<&str>,
    max_tokens: Option<usize>,
    brief: Option<&BriefRegistry>,
) -> Result<Value, RdyError> {
    // With a briefing the caller's budget covers both halves: the hits and the briefing.
    let total = max_tokens.unwrap_or(DEFAULT_SEARCH_TOKENS);
    let (search_tokens, briefing_tokens) = if brief.is_some() {
        (Some(total / 2), Some(total - total / 2))
    } else {
        (max_tokens, None)
    };
    let r = st_.search_input(scope, input, page, search_tokens)?;
    // The page's hits, and the blocks of each entity sheet: a call whose every hit is held by a
    // sheet still gets a briefing over the sheet's blocks.
    let mut ids: Vec<String> = Vec::new();
    if brief.is_some() {
        let hits = r
            .matches
            .iter()
            .flat_map(|m| std::iter::once(&m.id).chain(m.also.iter().map(|a| &a.id)));
        let sheets = r.entities.iter().flat_map(|e| {
            std::iter::once(&e.id)
                .chain(e.facts.iter().map(|b| &b.id))
                .chain(e.also_described_in.iter().map(|b| &b.id))
        });
        // the order of first sight, de-duplicated in O(1) a step
        let mut seen: std::collections::HashSet<&String> = std::collections::HashSet::new();
        for id in hits.chain(sheets) {
            if seen.insert(id) {
                ids.push(id.clone());
            }
        }
    }
    let briefing = match brief {
        Some(registry) if !ids.is_empty() => {
            // A briefing that fails fails the call: never a token without its briefing.
            let b = st_.brief(scope, &Coverage { ids, path: None }, briefing_tokens)?;
            b.register(registry);
            Some(serialize_briefing(&b)?)
        }
        _ => None,
    };
    let mut v = serde_json::to_value(&r).map_err(|e| {
        RdyError::new(
            E_INTERNAL,
            format!("a search result did not serialize: {e}"),
            "report this as a bug in rdy",
        )
    })?;
    if let (Some(b), Some(o)) = (briefing, v.as_object_mut()) {
        o.insert("briefing".to_string(), b);
    }
    Ok(v)
}

/// The ops of `rdy_links`, as its refusal names them.
pub const LINKS_OPS: &str = "list, show, refs";

/// The fix of an `op` `rdy_links` does not have.
const LINKS_OP_FIX: &str = "use op list, show or refs";

/// What `rdy_links` takes: `op` is `list` (the default), `show` or `refs`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinksInput<'a> {
    pub op: Option<&'a str>,
    pub alias: Option<&'a str>,
}

/// The reply of `rdy_links` on `scope` as a read call names it; None is canon, which is what
/// `rdy_links` reads.
pub fn links_reply(
    read: &ReadState,
    scope: &Option<String>,
    input: &LinksInput<'_>,
) -> Result<Value, RdyError> {
    let resolved = match scope {
        None => Scope::Canon,
        Some(_) => scope_of("canon", read, scope)?,
    };
    links_reply_at(read, &resolved, input)
}

/// [`links_reply`] on a scope the caller resolved itself: canon, or one landing. The links are
/// the `repo_link` blocks of the scope's state, beside what the store's foreign log holds now.
pub fn links_reply_at(
    read: &ReadState,
    scope: &Scope,
    input: &LinksInput<'_>,
) -> Result<Value, RdyError> {
    match scope {
        Scope::Canon => links_of(read, input),
        Scope::At(h) if read.canon_head() == Some(*h) => links_of(read, input),
        Scope::At(h) => {
            read.ensure_current_epoch()?;
            let out = links_of(&state_ending_at(read, *h), input)?;
            read.ensure_current_epoch()?;
            Ok(out)
        }
        _ => Err(RdyError::new(
            E_BAD_INPUT,
            "the links are read at canon or at one landing",
            "use canon, tag:<version> or landing:<id>",
        )),
    }
}

/// The links of the state's canon.
fn links_of(read: &ReadState, input: &LinksInput<'_>) -> Result<Value, RdyError> {
    fn json<T: Serialize>(v: T) -> Result<Value, RdyError> {
        serde_json::to_value(v).map_err(|e| {
            RdyError::new(
                E_INTERNAL,
                format!("a links reply did not serialize: {e}"),
                "report this as a bug in rdy",
            )
        })
    }
    let bad = |what: String, fix: String| Err(RdyError::new(E_BAD_INPUT, what, fix));
    match (input.op.unwrap_or("list"), input.alias) {
        ("list", None) => json(read.links()?),
        ("list", Some(_)) => bad(
            "list takes no alias".into(),
            "pass op show or refs with alias, or leave alias out".into(),
        ),
        ("show", Some(alias)) => json(read.link_show(alias)?),
        ("show", None) => bad(
            "show needs an alias".into(),
            "pass the alias of a repo link: rdy_links lists them".into(),
        ),
        ("refs", alias) => json(read.link_refs(alias)?),
        (other, _) => bad(
            format!("unknown op {other:?}"),
            format!("{LINKS_OP_FIX}: {LINKS_OPS}"),
        ),
    }
}

/// The fix of a trace root that names no block.
pub const TRACE_UNKNOWN_FIX: &str = "check the id with rdy_search";

/// The options of a trace from a boundary's arguments (D-1876T): the same token limit as every
/// read, then the closed depth range (a signed depth, so -1 is refused as 0 and 9 are), and the
/// defaults of a trace: depth 3, no detail and 1000 tokens, not the 4000 of a generic read.
pub fn trace_options(
    depth: Option<i64>,
    detail: Option<bool>,
    max_tokens: Option<usize>,
) -> Result<TraceOptions, RdyError> {
    check_tokens(max_tokens)?;
    Ok(TraceOptions {
        depth: depth.map_or(Ok(TRACE_DEFAULT_DEPTH), check_depth)?,
        detail: detail.unwrap_or(false),
        max_tokens: max_tokens.unwrap_or(TRACE_DEFAULT_TOKENS),
    })
}

/// A refusal of the root of a trace with the trace's own fix when the root names no block; the
/// scope's `E_NOT_FOUND` and a reference's parse errors are kept as they are.
pub fn trace_root_error(mut e: RdyError) -> RdyError {
    if e.code == E_UNKNOWN_BLOCK {
        e.fix = TRACE_UNKNOWN_FIX.into();
    }
    e
}

/// What `rdy_trace` takes, less the scope.
#[derive(Clone, Copy, Debug, Default)]
pub struct TraceInput<'a> {
    /// A block id or a path; also `id@version` or a whole ref line.
    pub id: &'a str,
    pub depth: Option<i64>,
    pub detail: Option<bool>,
    pub max_tokens: Option<usize>,
}

/// The reply of `rdy_trace` on `scope` as a read call names it; `view` is the session view it
/// resolves against (see [`scope_of`]).
pub fn trace_reply(
    read: &ReadState,
    view: &str,
    scope: &Option<String>,
    input: &TraceInput<'_>,
) -> Result<Value, RdyError> {
    let options = trace_options(input.depth, input.detail, input.max_tokens)?;
    let (scope, id) = read_target(view, read, input.id, scope).map_err(trace_root_error)?;
    trace_reply_at(read, &scope, &id, options)
}

/// [`trace_reply`] on a scope, a root and options the caller resolved itself. The engine owns
/// the token cut: the reply is not budgeted again.
pub fn trace_reply_at(
    read: &ReadState,
    scope: &Scope,
    id: &BlockId,
    options: TraceOptions,
) -> Result<Value, RdyError> {
    serde_json::to_value(read.trace(scope, id, options)?).map_err(|e| {
        RdyError::new(
            E_INTERNAL,
            format!("a trace did not serialize: {e}"),
            "report this as a bug in rdy",
        )
    })
}

/// What `rdy_brief` takes, less the scope.
#[derive(Clone, Copy, Debug, Default)]
pub struct BriefInput<'a> {
    pub ids: Option<&'a [String]>,
    pub path: Option<&'a str>,
    pub code_path: Option<&'a str>,
    /// Continue a cut briefing: its `next` cursor. Needs a registry.
    pub page: Option<&'a str>,
    pub max_tokens: Option<usize>,
}

/// The reply of `rdy_brief` on `scope` as a read call names it; `view` is the session view it
/// resolves against (see [`scope_of`]). See [`brief_reply_at`] for `registry`.
pub fn brief_reply(
    read: &ReadState,
    view: &str,
    scope: &Option<String>,
    input: &BriefInput<'_>,
    registry: Option<&BriefRegistry>,
) -> Result<Value, RdyError> {
    let scope = scope_of(view, read, scope)?;
    brief_reply_at(read, &scope, input, registry)
}

/// The briefing of one `rdy_brief` call on a scope the caller resolved itself: a continued page,
/// a code file's, or the blocks' and paths'. With a `registry` the briefing is registered there,
/// so its token can be cited and its pages read. With none nothing is registered, the reply has
/// no token and no cursor, and `page` is refused.
pub fn brief_reply_at(
    read: &ReadState,
    scope: &Scope,
    input: &BriefInput<'_>,
    registry: Option<&BriefRegistry>,
) -> Result<Value, RdyError> {
    if let Some(cursor) = input.page {
        if input.ids.is_some() || input.path.is_some() || input.code_path.is_some() {
            return Err(e_page_alone());
        }
        let Some(reg) = registry else {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "page continues a briefing a session registered: this read has none",
                "omit page, and narrow the briefing with ids, path or max_tokens",
            ));
        };
        return serialize_briefing(&read.brief_page(scope, reg, cursor, input.max_tokens)?);
    }
    if let Some(code_path) = input.code_path {
        if input.ids.is_some() || input.path.is_some() {
            return Err(e_code_path_alone());
        }
        let b = read.brief_code(scope, code_path, None, input.max_tokens)?;
        return issued(&b, &b.briefing, registry);
    }
    let b = read.brief(
        scope,
        &Coverage {
            ids: input.ids.map(<[String]>::to_vec).unwrap_or_default(),
            path: input.path.map(str::to_string),
        },
        input.max_tokens,
    )?;
    issued(&b, &b, registry)
}

/// The reply `whole`, whose briefing is `briefing`: registered in `registry`, or without its
/// token and cursor.
fn issued<T: Serialize>(
    whole: &T,
    briefing: &Briefing,
    registry: Option<&BriefRegistry>,
) -> Result<Value, RdyError> {
    if let Some(reg) = registry {
        briefing.register(reg);
        return serialize_briefing(whole);
    }
    let mut v = serialize_briefing(whole)?;
    if let Some(o) = v.as_object_mut() {
        o.remove("next");
        if let Some(base) = o.get_mut("base").and_then(Value::as_object_mut) {
            base.remove("token");
        }
    }
    Ok(v)
}

/// A briefing as the reply carries it.
pub fn serialize_briefing<T: Serialize>(b: &T) -> Result<Value, RdyError> {
    serde_json::to_value(b).map_err(|e| {
        RdyError::new(
            E_INTERNAL,
            format!("a briefing did not serialize: {e}"),
            "report this as a bug in rdy",
        )
    })
}

/// The most BLOCK objects a content-hash read visits (D-FP6Y1): a read past it is refused.
pub const CONTENT_SCAN_MAX_OBJECTS: usize = 100_000;

/// The most stored payload bytes a content-hash read charges, each object's before it is
/// decoded: a read past it is refused.
pub const CONTENT_SCAN_MAX_BYTES: u64 = 67_108_864;

/// The fewest and the most hex digits of a content-hash pin.
const CONTENT_PIN_DIGITS: std::ops::RangeInclusive<usize> = 12..=64;

/// D-FP6Y1: the stored block a content pin `<id>@<content hash>` names, read alone: the latest
/// stored version of the block with that content hash, before the read's boundary. It carries
/// no live tree: no scope, descendants, ancestors or graph facts.
#[derive(Clone, Debug)]
pub struct StoredContent {
    /// The stored version, or its stub when a redaction removed its content.
    pub block: rdy_model::Block,
    /// The hash of its BLOCK object: its version.
    pub object_hash: rdy_model::Hash,
    /// Its whole content hash, the one a pin records.
    pub content_hash: rdy_model::Hash,
}

/// A content pin as the grammar reads it: the local block id and the lower-case hex prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentPin {
    pub id: BlockId,
    pub prefix: String,
}

/// The bounds and the content hash of one content-hash scan. Production uses
/// [`ContentScan::default`]; a test may lower a bound or inject the hash. A bound above the
/// production bound is read as the production bound.
#[doc(hidden)]
pub struct ContentScan<'a> {
    pub max_objects: usize,
    pub max_bytes: u64,
    pub content_hash: &'a dyn Fn(&rdy_model::Block, &rdy_model::Tracking) -> rdy_model::Hash,
}

fn stored_content_hash(b: &rdy_model::Block, t: &rdy_model::Tracking) -> rdy_model::Hash {
    b.content_hash_with(t)
}

impl Default for ContentScan<'static> {
    fn default() -> Self {
        ContentScan {
            max_objects: CONTENT_SCAN_MAX_OBJECTS,
            max_bytes: CONTENT_SCAN_MAX_BYTES,
            content_hash: &stored_content_hash,
        }
    }
}

/// What one content-hash scan did (a test hook): the eligible objects it visited, the payload
/// bytes it charged, the objects it decoded and the most distinct matching hashes it kept.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentScanCounts {
    pub visited: usize,
    pub bytes: u64,
    pub decoded: usize,
    pub retained: usize,
}

fn content_pin_error(message: String, fix: impl Into<String>) -> RdyError {
    RdyError::new(E_BAD_INPUT, message, fix)
}

/// D-FP6Y1's grammar: whether `input` is a content pin, `<id>@<12 to 64 hex digits>` (or a ref
/// line with that head). None leaves the input to the tag and unpinned reads: no pin, a suffix
/// that is not hex, or an exact existing tag name, which wins before the hash grammar. An all-hex
/// suffix of another length, or a left side that is not one local block id (a path, key, foreign
/// ref or section selector), is refused.
pub fn content_pin(read: &ReadState, input: &str) -> Result<Option<ContentPin>, RdyError> {
    // a malformed ref is the existing reads' to refuse
    let Ok(t) = rdy_model::reference::parse_target(input) else {
        return Ok(None);
    };
    let Some(version) = t.version.as_deref() else {
        return Ok(None);
    };
    // `<id>@<hash>#<slug>`: the existing reads split the section before the pin, so the pin is
    // the text before `#` (a ref line keeps its bracketed head whole)
    let bracketed = input.trim_start().starts_with('[');
    let (suffix, section) = match version.split_once('#') {
        Some((pin, _)) if !bracketed => (pin, true),
        _ => (version, false),
    };
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    if read.reader().get_ref(&format!("tag/{suffix}"))?.is_some() {
        return Ok(None);
    }
    if !CONTENT_PIN_DIGITS.contains(&suffix.len()) {
        return Err(content_pin_error(
            "a content hash needs 12 to 64 hex digits".into(),
            "give a tag name or a content hash of 12 to 64 hex digits",
        ));
    }
    match BlockId::parse(&t.id) {
        Ok(id) if !section => Ok(Some(ContentPin {
            id,
            prefix: suffix.to_ascii_lowercase(),
        })),
        _ => Err(content_pin_error(
            "a content-hash read needs a local block id".into(),
            "use <id>@<content hash> with a local block id",
        )),
    }
}

/// D-FP6Y1: the stored block the content pin `input` names, or None when `input` is no content
/// pin (see [`content_pin`]): the tag and unpinned reads take it. `scope` is the caller's
/// explicit scope; a content pin takes none, canon included (a session's default view is not an
/// explicit scope).
pub fn resolve_stored_content(
    read: &ReadState,
    input: &str,
    scope: Option<&str>,
) -> Result<Option<StoredContent>, RdyError> {
    resolve_stored_content_with(
        read,
        input,
        scope,
        &ContentScan::default(),
        &mut ContentScanCounts::default(),
    )
}

/// [`resolve_stored_content`] with the scan's bounds and content hash given, and its counts.
#[doc(hidden)]
pub fn resolve_stored_content_with(
    read: &ReadState,
    input: &str,
    scope: Option<&str>,
    scan: &ContentScan<'_>,
    counts: &mut ContentScanCounts,
) -> Result<Option<StoredContent>, RdyError> {
    let Some(pin) = content_pin(read, input)? else {
        return Ok(None);
    };
    if scope.is_some() {
        return Err(content_pin_error(
            format!(
                "{}@{} reads pinned content and cannot take scope",
                pin.id, pin.prefix
            ),
            format!(
                "drop the scope; {}@<content hash> reads a pinned version",
                pin.id
            ),
        ));
    }
    scan_stored_content(read, &pin, scan, counts).map(Some)
}

/// One matching content hash and its latest stored version so far.
struct ContentMatch {
    content: rdy_model::Hash,
    at: rdy_store::segment::Location,
    object: rdy_model::Hash,
    block: rdy_model::Block,
}

/// The scan behind [`resolve_stored_content_with`]: every stored BLOCK object before the read's
/// boundary, once each, its stored length charged before it is decoded. At most two distinct
/// matching content hashes are kept; within one, the greatest log location wins.
fn scan_stored_content(
    read: &ReadState,
    pin: &ContentPin,
    scan: &ContentScan<'_>,
    counts: &mut ContentScanCounts,
) -> Result<StoredContent, RdyError> {
    // an absent older match cannot be ruled out behind the frontier
    read.require_complete_history()?;
    let max_objects = scan.max_objects.min(CONTENT_SCAN_MAX_OBJECTS);
    let max_bytes = scan.max_bytes.min(CONTENT_SCAN_MAX_BYTES);
    let reader = read.reader();
    let end = read.seq();
    let tracking = std::sync::Arc::clone(reader.tracking());
    let mut found: Vec<ContentMatch> = Vec::with_capacity(2);
    let mut refusal: Option<RdyError> = None;
    let over = |what: String| {
        RdyError::new(
            E_LIMIT,
            format!("content-hash read exceeds {what}"),
            "read a tagged version instead",
        )
    };
    let walked = reader.for_each_object_of(rdy_store::kinds::BLOCK, |h| {
        // a retained read sees only the objects before its boundary
        let Some(at) = reader.kind_location(rdy_store::kinds::BLOCK, &h)? else {
            return Ok(());
        };
        if at >= end {
            return Ok(());
        }
        counts.visited += 1;
        let stop = || rdy_store::StoreError::Decode("content-hash read stopped".into());
        if counts.visited > max_objects {
            refusal = Some(over(format!("{max_objects} block versions")));
            return Err(stop());
        }
        let len = reader.stored_len(rdy_store::kinds::BLOCK, &h)?;
        match counts.bytes.checked_add(len) {
            Some(n) if n <= max_bytes => counts.bytes = n,
            _ => {
                refusal = Some(over(format!("{max_bytes} payload bytes")));
                return Err(stop());
            }
        }
        let block = match reader.get_block(&h) {
            Ok(b) => b,
            // removed content with no residue keeps no id or content to match
            Err(rdy_store::StoreError::Redacted { .. }) => return Ok(()),
            Err(e) => return Err(e),
        };
        counts.decoded += 1;
        if block.id != pin.id {
            return Ok(());
        }
        let content = (scan.content_hash)(&block, &tracking);
        if !content.to_string().starts_with(&pin.prefix) {
            return Ok(());
        }
        let next = ContentMatch {
            content,
            at,
            object: h,
            block,
        };
        match found.iter().position(|m| m.content == content) {
            Some(i) if at > found[i].at => found[i] = next,
            Some(_) => {}
            // a third distinct hash adds nothing: two already make the prefix ambiguous
            None if found.len() < 2 => found.push(next),
            None => {}
        }
        counts.retained = found.len();
        Ok(())
    });
    if let Some(e) = refusal {
        return Err(e);
    }
    walked?;
    let mut found = found.into_iter();
    match (found.next(), found.next()) {
        (Some(m), None) => Ok(StoredContent {
            block: m.block,
            object_hash: m.object,
            content_hash: m.content,
        }),
        (None, _) => Err(RdyError::new(
            E_NOT_FOUND,
            format!("no stored content of {} matches {}", pin.id, pin.prefix),
            "check the block id and content hash",
        )),
        (Some(_), Some(_)) => Err(content_pin_error(
            format!(
                "content hash {} matches more than one content hash of {}",
                pin.prefix, pin.id
            ),
            "use the full content hash",
        )),
    }
}

/// The one-block tree of a stored content block read alone: no ancestor and no descendant.
fn stored_tree(sc: &StoredContent) -> crate::Materialized {
    let b = &sc.block;
    crate::Materialized::build(
        rdy_model::StateSnapshot {
            blocks: [(b.id.clone(), sc.object_hash)].into(),
        },
        [(b.id.clone(), b.clone())].into(),
    )
}

/// The read of a stored content block alone, in `format`, after any pattern: the single-block
/// formatters, with no scope facts (status, suspects, conflicts, justification or as-built) and
/// a one-block tree, so no ancestor is invented and no descendant is read.
pub fn stored_content_entries(
    sc: &StoredContent,
    format: &str,
    pattern: Option<&Pattern>,
) -> Result<ReadEntries, RdyError> {
    if !["compact", "markdown", "yaml"].contains(&format) {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("unknown format {format:?}"),
            "use compact, markdown or yaml",
        ));
    }
    let b = &sc.block;
    let one = stored_tree(sc);
    let markdown = || {
        if b.is_redacted() {
            return format!("`{}` {}", b.id, crate::source_body(b));
        }
        markdown::block_markdown(b, &one, markdown::doc_depth(&one, b), None)
    };
    // the same bound and matching as a scoped read: a /regex/ is refused before it runs on text
    // over READ_REGEX_HAYSTACK_MAX, counted over every candidate line
    let is_regex = matches!(pattern, Some(Pattern::Regex(_)));
    let haystack = std::cell::Cell::new(0usize);
    let entry = |counting: bool| -> Option<String> {
        let keeps = |line: &str| {
            let Some(p) = pattern else {
                return true;
            };
            if counting {
                haystack.set(haystack.get().saturating_add(line.len() + 1));
                return false;
            }
            p.matches(line)
        };
        match format {
            "yaml" | "markdown" => {
                let text = if format == "yaml" {
                    block_to_yaml(b)
                } else {
                    markdown()
                };
                (pattern.is_none() || text.lines().any(keeps)).then_some(text)
            }
            _ => {
                let head = format!("{} {}: {}", b.id, b.block_type, compact_summary(b));
                let body = code_lines(b);
                let matching: Vec<&String> = body.iter().filter(|l| keeps(l)).collect();
                let hit = pattern.is_none()
                    || keeps(&head)
                    || !matching.is_empty()
                    || markdown_hit(&markdown(), b, &keeps);
                hit.then(|| {
                    let shown: Vec<&String> = if pattern.is_some() {
                        matching
                    } else {
                        body.iter().collect()
                    };
                    let mut lines = vec![head.clone()];
                    for l in shown {
                        lines.push(if l.is_empty() {
                            "  |".to_string()
                        } else {
                            format!("  | {l}")
                        });
                    }
                    lines.join("\n")
                })
            }
        }
    };
    if is_regex {
        entry(true);
        if haystack.get() > READ_REGEX_HAYSTACK_MAX {
            return Err(RdyError::new(
                E_LIMIT,
                format!(
                    "the read is too large to match a regex against ({} bytes; the limit is 4 MiB)",
                    haystack.get()
                ),
                "narrow the read with #section, or use a plain-text pattern",
            ));
        }
    }
    let mut entries: Vec<String> = entry(false).into_iter().collect();
    // a block read alone marks its own end, and never a doc's
    let marked = format == "markdown";
    if marked && let Some(e) = entries.first_mut() {
        let marks = markdown::end_marks(&one, b, e, None);
        e.push_str(&marks);
    }
    let ids = vec![b.id.clone(); entries.len()];
    let sep = match format {
        "yaml" => "---\n",
        "markdown" => "\n\n",
        _ => "\n",
    };
    Ok(ReadEntries {
        root: b.id.clone(),
        format: format.to_string(),
        matched: pattern.map(|_| entries.len()),
        as_built: vec![None; entries.len()],
        as_built_warnings: vec![None; entries.len()],
        entries,
        ids,
        sep,
        conflict: None,
        warnings: vec![],
        marks: marked.then(Default::default),
    })
}

/// `rdy show` of a stored content block: its stored id, type, version, fields, body and parent,
/// its whole `content_hash` and `pinned: true`. The graph and history it cannot know of old
/// content are empty or null, never filled from canon. A stub names its redaction.
pub fn stored_content_show(sc: &StoredContent) -> Value {
    let b = &sc.block;
    let fields: serde_json::Map<String, Value> = b
        .fields
        .iter()
        .map(|(k, v)| (k.clone(), crate::query::field_json(v)))
        .collect();
    let mut v = json!({
        "id": b.id.to_string(),
        "block_type": b.block_type,
        "version": sc.object_hash.to_string(),
        "fields": fields,
        "body": b.body,
        "doc": null,
        "parent": b.parent.as_ref().map(|p| p.to_string()),
        "children": [],
        "outgoing": [],
        "incoming": [],
        "status": null,
        "status_words": null,
        "governing": [],
        "suspects": [],
        "justification": null,
        "history": [],
        "history_more": false,
        "content_hash": sc.content_hash.to_string(),
        "pinned": true,
    });
    if let Some(h) = b.redaction() {
        v["redaction"] = json!({"id": h.to_string()});
    }
    v
}

/// How many versions `rdy_context` carries of a block's history.
pub const CONTEXT_HISTORY: usize = 20;

/// The most ids one `rdy_context` call may name (D-S033V). A path is bounded by the budget.
pub const CONTEXT_MAX_IDS: usize = 100;

/// How many cut ids a many-block `rdy_context` reply names, to continue at.
const CONTEXT_OMITTED_NAMED: usize = 20;

/// What a `rdy_context` call names: exactly one of these.
#[derive(Clone, Copy, Debug)]
pub enum ContextSelector<'a> {
    /// The ids, in the caller's order.
    Ids(&'a [String]),
    /// A block, folder or doc: its blocks in tree order, itself first.
    Path(&'a str),
}

/// One block's context as `rdy_context` returns it for a single id: the context, its conflict,
/// and (with `history`, outside inflight) its justification and newest versions.
pub fn context_value(
    st_: &ReadState,
    scope: &Scope,
    id: &BlockId,
    history: bool,
) -> Result<Value, RdyError> {
    let ctx = st_.context(scope, id)?;
    let mut v = serde_json::to_value(ctx).expect("context json");
    if let Some(c) = st_.conflict_info(scope, id)? {
        v["conflict"] = json!(c);
    }
    // cgr1: inflight is an analysis scope with no history; its context carries `inflight` instead
    if history && *scope != Scope::Inflight {
        let h = st_.history(scope, id, CONTEXT_HISTORY)?;
        v["justification"] = json!(h.entries.first().and_then(|e| e.justification.clone()));
        v["history_more"] = json!(h.more);
        v["history"] = json!(h.entries);
    }
    Ok(v)
}

/// `text` cut to `max` characters, marked with an ellipsis.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}

fn context_input_error(message: impl Into<String>, fix: &str) -> RdyError {
    RdyError::new(E_BAD_INPUT, message, fix)
}

/// The reply of `rdy_context` for many blocks (D-S033V): `{blocks: [...]}`, read from the one
/// snapshot `st_` and the one `scope`. Each block is its single-id context without the history
/// (a missing id is `{id, error}` and costs the others nothing). The reply fits `max_tokens`:
/// whole blocks from the front, then `truncated`, `omitted` (how many blocks left) and
/// `omitted_ids` (the first of them, to read next). A local error says what the scope refuses
/// and never what another scope holds.
pub fn context_set_reply(
    st_: &ReadState,
    view: &str,
    scope: &Option<String>,
    selector: ContextSelector<'_>,
    max_tokens: usize,
) -> Result<Value, RdyError> {
    let scope = scope_of(view, st_, scope)?;
    // each entry: the text the caller used, and what it resolved to in this scope
    let mut entries: Vec<(String, Result<BlockId, RdyError>)> = vec![];
    match selector {
        ContextSelector::Ids(ids) => {
            if ids.is_empty() {
                return Err(context_input_error(
                    "ids is empty",
                    "name at least one id, or use id or path",
                ));
            }
            if ids.len() > CONTEXT_MAX_IDS {
                return Err(RdyError::new(
                    E_LIMIT,
                    format!(
                        "ids names {} blocks, over the limit of {CONTEXT_MAX_IDS}",
                        ids.len()
                    ),
                    format!(
                        "name at most {CONTEXT_MAX_IDS} ids, or read a folder or doc with path"
                    ),
                ));
            }
            if ids.iter().any(|t| t.trim().is_empty()) {
                return Err(context_input_error(
                    "ids holds an empty id",
                    "name each block by an id, key or path",
                ));
            }
            let mut seen_text = std::collections::BTreeSet::new();
            let mut seen_id = std::collections::BTreeSet::new();
            for t in ids {
                let t = t.trim();
                if !seen_text.insert(t.to_string()) {
                    continue;
                }
                let found = if rdy_model::reference::foreign_ref(t).is_some() {
                    Err(RdyError::new(
                        E_BAD_INPUT,
                        "a cited block has no local context in a set",
                        "read it alone with id",
                    ))
                } else if t.contains('@') {
                    Err(RdyError::new(
                        E_BAD_INPUT,
                        "a pinned id reads under its own version",
                        "read it alone with id",
                    ))
                } else {
                    st_.resolve_id(&scope, t)
                        // the resolve error names what this scope holds, nothing of another
                        .map_err(|e| {
                            // the fix of a missing block may name another view that holds it
                            let fix = if e.code == E_UNKNOWN_BLOCK {
                                "check the id with rdy_overview or rdy_search".to_string()
                            } else {
                                e.fix
                            };
                            RdyError::new(e.code, clip(&e.message, 120), fix)
                        })
                };
                match found {
                    Ok(id) if !seen_id.insert(id.clone()) => {}
                    other => entries.push((clip(t, 80), other)),
                }
            }
        }
        ContextSelector::Path(text) => {
            if text.trim().is_empty() {
                return Err(context_input_error(
                    "path is empty",
                    "pass a folder, doc or block: an id, key or path",
                ));
            }
            let root = st_.resolve_id(&scope, text.trim())?;
            let m = st_.materialized(&scope)?;
            let first = m.get(&root).ok_or_else(|| {
                RdyError::new(
                    E_UNKNOWN_BLOCK,
                    format!("no block {root}"),
                    "check the path with rdy_overview",
                )
            })?;
            let mut stack = vec![first];
            while let Some(b) = stack.pop() {
                entries.push((b.id.to_string(), Ok(b.id.clone())));
                stack.extend(m.children(Some(&b.id)).into_iter().rev());
            }
        }
    }
    // the reply's own frame, then whole blocks while they fit
    let total = entries.len();
    let frame =
        tokens_of(&json!({"blocks": [], "truncated": true, "omitted": total, "omitted_ids": []}))
            + 40;
    let room = max_tokens.saturating_sub(frame);
    let (mut blocks, mut used) = (vec![], 0usize);
    for (text, found) in &entries {
        let item = match found {
            Ok(id) => match context_value(st_, &scope, id, false) {
                Ok(v) => v,
                Err(e) => item_error(text, e.clone()),
            },
            Err(e) => item_error(text, e.clone()),
        };
        let cost = tokens_of(&item) + 1;
        if used + cost > room {
            // a first block that alone outgrows the budget is cut to it, so a read always moves
            if blocks.is_empty() {
                blocks.push(budget(item, Some(room.max(1))));
            }
            break;
        }
        used += cost;
        blocks.push(item);
    }
    let kept = blocks.len();
    let mut out = json!({"blocks": blocks});
    if kept < total {
        let left: Vec<String> = entries[kept..]
            .iter()
            .take(CONTEXT_OMITTED_NAMED)
            .map(|(t, _)| t.clone())
            .collect();
        out["truncated"] = json!(true);
        out["omitted"] = json!(total - kept);
        out["omitted_ids"] = json!(left);
    }
    Ok(out)
}

/// A block's local error in a many-block reply. The fix of a missing block may name another
/// view that holds it, so it is replaced; what a scope does not hold is all the caller learns.
fn item_error(text: &str, e: RdyError) -> Value {
    let fix = if e.code == E_UNKNOWN_BLOCK {
        "check the id with rdy_overview or rdy_search".to_string()
    } else {
        e.fix
    };
    json!({"id": text, "error": {"code": e.code, "message": clip(&e.message, 120), "fix": fix}})
}
