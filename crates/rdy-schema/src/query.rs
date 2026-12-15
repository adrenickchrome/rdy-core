//! A query starts with the existing filter grammar and then reads value or block stages.
//! Stage separators are recognized only after a complete filter expression or stage.
use crate::Pack;
use crate::filter::{self, Dir, Field, Filter, Kind, LinkKind, Needs, Token};
use rdy_model::did_you_mean::nearest;
use std::collections::BTreeSet;
use std::fmt;
use std::ops::Range;

pub const MAX_QUERY_CHARS: usize = 4_000;
pub const MAX_STAGES: usize = 16;
pub const QUERY_GUIDE: &str = "A query is a filter followed by zero or more stages, each after a | that stands alone as a word where the preceding expression can end. key = a|b and key = | remain filter values. Stages: where <filter> keeps rows whose current block matches; follow <in|out> <link> [min..max] [as name] walks one link kind; select <columns> emits values; count or count by <columns> counts rows; distinct [columns] keeps the first equal row; sort <column> [asc|desc] ... orders rows; limit <n> keeps the first n rows. The first filter binds each matching block as start in reading order. A bare column reads the current block; start.key or another name's key reads that binding. A follow binds its reached block as its name, or follow1, follow2, etc. Its breadth-first walk visits each block once per input row, excludes its source, and yields by hop count then reading order. Names are case-insensitive, start with a letter, have 1 to 32 letters, digits or _, and cannot repeat or be reserved. After select or count, only sort, limit and distinct may follow, and they name emitted columns; distinct with no column compares emitted values only.\n\nColumns: id, key, type, trait, path, doc, area, lifecycle, status, suspect, tension, coverage, planned, since, summary, depth, via and fields.<name> (authored name keeps its case). count is a column only after count. Missing facts are null, not omitted; area and trait are lists, and start.depth is 0 with empty start.via. A reached block's depth is its hop count and via lists the intermediate ids on its first shortest path. Without select or count, columns are earlier bindings' ids, then current id, type, path and summary. A filter returns blocks as {matches, total, next?}; rdy_query with query returns {columns, rows, total, next?, steps}, with values ordered by columns. rdy q with no stage keeps the old filter output byte for byte; with stages it prints rows, using - for null, and --json gives the row result without paging. MCP max_tokens defaults to 4,000 and is at most 100,000; a cut page drops rows from the end and next is passed as page with the same query and scope. steps measures the whole query and stays the same across pages of an unchanged scope.\n\nOrder: the first filter uses reading order. follow preserves input order, then hop count and reading order. sort is stable, count by groups in ascending value order, and distinct keeps the first row. Values compare false, true, integers numerically, strings by UTF-8 bytes, then lists and maps by canonical JSON bytes; null comes last in either direction. No floats; counts are the only aggregate. Limits: 4,000,000 steps, 250,000 rows after any stage, 4,000 characters of query text, 16 stages, 1 to 250,000 for limit and 1..3 hops per follow. Each filter part retains its 2,000-character, nesting depth 16 and 3 nested link tests bounds. Over-budget steps or rows give E_LIMIT; malformed query text gives E_BAD_INPUT with a column and a query-guide fix.\n\nA query reads one project's blocks, fields, derived values and links at one scope and never writes. Use canon, a view name or view:<name>, inflight, proposal:P-x@n, landing:<hash> or tag:<version> as a scope parameter, not query text. MCP defaults to the session view; rdy q defaults to canon. A coverage read in proposal: or a past landing: or tag: scope retains the filter's refusal. tension is the exception to scope and time determinism: it reads current open tensions at read time, even for past scopes. Queries do not read history, view lists or landing lists; use rdy_diff or rdy_log for those. Pack rules retain filters, not queries. Ranked text search belongs to rdy_search. Query text has no version number; valid meanings only grow under the contract rule.\n\nExamples:\ntype = decision and status = live | follow in implements | count by start.key | sort count desc | limit 10\npath ^= reference and planned = true | follow out decided_by as d | select path id d.id d.key d.status\nid = D-W2HXR | follow in references 1..3 | select id path depth via\ntype = decision | count by status";
const FIX: &str = "read the query guide in rdy_schema, or run rdy q --help";
const STAGES: [&str; 7] = [
    "where", "follow", "select", "count", "distinct", "sort", "limit",
];
const FIELDS: [&str; 19] = [
    "id",
    "key",
    "type",
    "trait",
    "path",
    "doc",
    "area",
    "lifecycle",
    "status",
    "suspect",
    "tension",
    "coverage",
    "planned",
    "since",
    "summary",
    "depth",
    "via",
    "count",
    "fields",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryError {
    pub column: usize,
    pub what: String,
}
impl QueryError {
    pub fn fix(&self) -> &'static str {
        FIX
    }
}
impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "query: {} at column {}", self.what, self.column)
    }
}
impl std::error::Error for QueryError {}
fn err(column: usize, what: impl Into<String>) -> QueryError {
    QueryError {
        column,
        what: what.into(),
    }
}
fn hint(what: String, name: &str, known: &[&str]) -> String {
    match nearest(name, known) {
        Some(n) => format!("{what}; did you mean {n}?"),
        None => what,
    }
}
fn chars(text: &str, byte: usize) -> usize {
    text[..byte].chars().count()
}
fn from_filter(e: filter::FilterError, base: usize) -> QueryError {
    err(base + e.column, e.what)
}

/// Absolute character offsets, zero-based and end-exclusive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spanned<T> {
    pub value: T,
    pub span: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BindingName(String);
impl BindingName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub binding: Option<BindingName>,
    pub field: Field,
    /// A computed column, distinct from an authored `fields.<name>`.
    pub computed: bool,
}
impl Column {
    pub fn parse(text: &str) -> Result<Self, QueryError> {
        column(text, 1, &BTreeSet::from(["start".to_string()]), false)
    }
    pub fn label(&self) -> String {
        let field = match &self.field {
            Field::Custom(n) if self.computed => n.clone(),
            Field::Custom(n) => format!("fields.{n}"),
            other => format!("{other:?}").to_ascii_lowercase(),
        };
        match &self.binding {
            Some(b) => format!("{}.{field}", b.as_str()),
            None => field,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortColumn {
    pub column: Spanned<Column>,
    pub descending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    Where(Filter),
    Follow {
        dir: Dir,
        kind: LinkKind,
        min: u8,
        max: u8,
        name: BindingName,
    },
    Select(Vec<Spanned<Column>>),
    Count(Vec<Spanned<Column>>),
    Distinct(Vec<Spanned<Column>>),
    Sort(Vec<SortColumn>),
    Limit(usize),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub filter: Filter,
    pub filter_span: Range<usize>,
    pub stages: Vec<Spanned<Stage>>,
}
impl Query {
    pub fn needs(&self) -> Needs {
        let mut needs = self.filter.needs();
        for stage in &self.stages {
            if let Stage::Where(f) = &stage.value {
                let n = f.needs();
                needs.suspect |= n.suspect;
                needs.coverage |= n.coverage;
                needs.tension |= n.tension;
            }
            let columns: &[Spanned<Column>] = match &stage.value {
                Stage::Select(v) | Stage::Count(v) | Stage::Distinct(v) => v,
                Stage::Sort(v) => {
                    for col in v {
                        match col.column.value.field {
                            Field::Suspect => needs.suspect = true,
                            Field::Coverage => needs.coverage = true,
                            Field::Tension => needs.tension = true,
                            _ => {}
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            for col in columns {
                match col.value.field {
                    Field::Suspect => needs.suspect = true,
                    Field::Coverage => needs.coverage = true,
                    Field::Tension => needs.tension = true,
                    _ => {}
                }
            }
        }
        needs
    }
}

fn column(
    text: &str,
    at: usize,
    names: &BTreeSet<String>,
    counted: bool,
) -> Result<Column, QueryError> {
    let (binding, field_text) = if let Some((first, rest)) = text.split_once('.') {
        if first.eq_ignore_ascii_case("fields") {
            (None, text)
        } else {
            let name = first.to_ascii_lowercase();
            if !names.contains(&name) {
                return Err(err(at, format!("unknown name {first}")));
            }
            (Some(BindingName(name)), rest)
        }
    } else {
        (None, text)
    };
    let f = field_text.to_ascii_lowercase();
    let computed = matches!(f.as_str(), "summary" | "depth" | "via" | "count");
    let field = match f.as_str() {
        "summary" | "depth" | "via" | "count" => {
            if f == "count" && !counted {
                return Err(err(at, "count is a column only after a count stage"));
            }
            // Virtual fields have no filter counterpart. They are carried as custom fields
            // with their reserved lower-case spelling until value evaluation is introduced.
            Field::Custom(f)
        }
        _ if f.starts_with("fields.") => {
            let raw = &field_text[7..];
            let valid = (1..=filter::MAX_FIELD_NAME).contains(&raw.len())
                && raw
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-');
            if !valid {
                return Err(err(
                    at,
                    "fields.<name> takes a name of 1 to 64 characters from -, _, letters and digits",
                ));
            }
            Field::Custom(raw.to_string())
        }
        _ if FIELDS.contains(&f.as_str()) => {
            // Reuse the filter field reader for all shared built-ins.
            let tokens = filter::tokenize(field_text);
            filter::field_of(&tokens[0]).map_err(|e| err(at + e.column - 1, e.what))?
        }
        _ => return Err(err(at, hint(format!("unknown column {text}"), &f, &FIELDS))),
    };
    Ok(Column {
        binding,
        field,
        computed,
    })
}

fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
fn reserved(name: &str) -> bool {
    STAGES.contains(&name) || FIELDS.contains(&name) || name == "start"
}
fn separator(t: &Token<'_>) -> bool {
    t.kind == Kind::Word && t.text == "|"
}
fn token_col(t: &Token<'_>, base: usize) -> usize {
    base + t.column
}
fn unexpected(t: &Token<'_>, base: usize) -> QueryError {
    err(
        token_col(t, base),
        format!("unexpected {}", t.text.chars().take(40).collect::<String>()),
    )
}
fn take<'a>(
    tokens: &'a [Token<'a>],
    i: &mut usize,
    base: usize,
) -> Result<&'a Token<'a>, QueryError> {
    let t = &tokens[*i];
    if *i + 1 < tokens.len() {
        *i += 1;
    }
    if let Kind::Bad(what) = &t.kind {
        return Err(err(token_col(t, base), what));
    }
    Ok(t)
}

/// Parse the full query against its actual pack. No stage is also a full valid filter.
pub fn parse(text: &str, pack: &Pack) -> Result<Query, QueryError> {
    parse_inner(text, Some(pack))
}

/// Whether a syntactically valid first filter is followed by a stage. This does not
/// resolve pack-specific types, values or links, and leaves invalid filters on the legacy path.
pub fn classify_stages(text: &str) -> bool {
    if text.chars().count() > MAX_QUERY_CHARS {
        return false;
    }
    let Ok((_, end)) = filter::parse_prefix(text, None) else {
        return false;
    };
    let t = filter::tokenize(&text[end..]);
    t.first().is_some_and(separator)
}

fn parse_inner(text: &str, pack: Option<&Pack>) -> Result<Query, QueryError> {
    if text.chars().nth(MAX_QUERY_CHARS).is_some() {
        return Err(err(1, "the query is longer than 4000 characters"));
    }
    // The first expression consumes values (including bare pipes) before looking for a separator.
    let (prefix, end) = filter::parse_prefix(text, pack).map_err(|e| from_filter(e, 0))?;
    let start = text.find(|c: char| !c.is_whitespace()).unwrap_or(0);
    let filter_span = chars(text, start)..chars(text, prefix.text.len());
    let mut query = Query {
        text: text.into(),
        filter: prefix,
        filter_span,
        stages: Vec::new(),
    };
    let mut pos = end;
    let mut names = BTreeSet::from(["start".to_string()]);
    let mut follows = 0;
    let mut projected = false;
    let mut counted = false;
    let mut emitted: Option<BTreeSet<String>> = None;
    loop {
        let base = chars(text, pos);
        let tokens = filter::tokenize(&text[pos..]);
        let Some(pipe) = tokens.first() else {
            unreachable!()
        };
        if pipe.kind == Kind::End {
            break;
        }
        if !separator(pipe) {
            return Err(unexpected(pipe, base));
        }
        let word = &tokens[1];
        if word.kind == Kind::End || separator(word) {
            return Err(err(token_col(word, base), "expected a stage"));
        }
        if query.stages.len() == MAX_STAGES {
            return Err(err(token_col(word, base), "more than 16 stages"));
        }
        if word.kind != Kind::Word {
            return Err(err(token_col(word, base), "expected a stage"));
        }
        let stage_name = word.text.to_ascii_lowercase();
        let stage_at = token_col(word, base);
        let mut i = 2;
        // A stage's last token is either its separator or end of the query.

        let stage = match stage_name.as_str() {
            "where" => {
                if projected {
                    return Err(err(
                        stage_at,
                        "where needs a block; put it before select and count",
                    ));
                }
                let begin = tokens[2].start + pos;
                let (f, consumed) = filter::parse_prefix(&text[begin..], pack)
                    .map_err(|e| from_filter(e, chars(text, begin)))?;
                // Resume at the next token in the complete text, rather than splitting on pipes.
                let limit = begin + consumed;
                while tokens[i].kind != Kind::End && pos + tokens[i].start < limit {
                    i += 1;
                }
                Stage::Where(f)
            }
            "follow" => {
                if projected {
                    return Err(err(
                        stage_at,
                        "follow needs a block; put it before select and count",
                    ));
                }
                let dir_token = take(&tokens, &mut i, base)?;
                let dir = if dir_token.text.eq_ignore_ascii_case("out") {
                    Dir::Out
                } else if dir_token.text.eq_ignore_ascii_case("in") {
                    Dir::In
                } else {
                    return Err(err(token_col(dir_token, base), "expected in or out"));
                };
                let link = take(&tokens, &mut i, base)?;
                if link.kind != Kind::Word || separator(link) {
                    return Err(err(token_col(link, base), "expected a link kind"));
                }
                let kind = match pack {
                    Some(p) => {
                        let part = format!("out {}", link.text);
                        let (f, _) = filter::parse_prefix(&part, Some(p))
                            .map_err(|e| from_filter(e, token_col(link, base) - 5))?;
                        if let filter::Expr::Linked { kind, .. } = f.expr {
                            kind
                        } else {
                            unreachable!()
                        }
                    }
                    None => {
                        if link.text.eq_ignore_ascii_case("contains") {
                            LinkKind::Contains
                        } else if link.text.eq_ignore_ascii_case("references") {
                            LinkKind::References
                        } else {
                            LinkKind::Link(link.text.to_string())
                        }
                    }
                };
                let mut min = 1;
                let mut max = 1;
                if tokens[i].kind == Kind::Word && tokens[i].text.contains("..") {
                    let range = take(&tokens, &mut i, base)?;
                    let parts = range.text.split_once("..");
                    let numbers = parts
                        .and_then(|(a, b)| Some((a.parse::<u8>().ok()?, b.parse::<u8>().ok()?)));
                    match numbers {
                        Some((a, b)) if (1..=3).contains(&a) && a <= b && b <= 3 => {
                            min = a;
                            max = b;
                        }
                        _ => {
                            return Err(err(
                                token_col(range, base),
                                "a range is <min>..<max> with 1 <= min <= max <= 3",
                            ));
                        }
                    }
                }
                follows += 1;
                let mut name = format!("follow{follows}");
                let mut name_col = stage_at;
                if tokens[i].text.eq_ignore_ascii_case("as") && tokens[i].kind == Kind::Word {
                    i += 1;
                    let t = take(&tokens, &mut i, base)?;
                    name_col = token_col(t, base);
                    if t.kind != Kind::Word || separator(t) {
                        return Err(err(name_col, "expected a name"));
                    }
                    name = t.text.to_ascii_lowercase();
                    if !valid_name(&name) {
                        return Err(err(
                            name_col,
                            "a name starts with a letter and has 1 to 32 letters, digits or _",
                        ));
                    }
                }
                if reserved(&name) || !names.insert(name.clone()) {
                    return Err(err(name_col, format!("name {name} is taken")));
                }
                Stage::Follow {
                    dir,
                    kind,
                    min,
                    max,
                    name: BindingName(name),
                }
            }
            "select" | "count" | "distinct" | "sort" => {
                if projected && (stage_name == "select" || stage_name == "count") {
                    return Err(err(
                        stage_at,
                        format!("{stage_name} cannot follow select or count"),
                    ));
                }
                let by = stage_name == "count"
                    && tokens[i].text.eq_ignore_ascii_case("by")
                    && tokens[i].kind == Kind::Word;
                if by {
                    i += 1;
                }
                if stage_name == "count"
                    && !by
                    && tokens[i].kind != Kind::End
                    && !separator(&tokens[i])
                {
                    return Err(unexpected(&tokens[i], base));
                }
                let mut columns = Vec::new();
                let mut sorts = Vec::new();
                let mut seen = BTreeSet::new();
                while tokens[i].kind != Kind::End && !separator(&tokens[i]) {
                    let t = take(&tokens, &mut i, base)?;
                    if t.kind != Kind::Word {
                        return Err(unexpected(t, base));
                    }
                    let at = token_col(t, base);
                    let c = column(t.text, at, &names, counted)?;
                    let label = c.label();
                    if !seen.insert(label.clone())
                        && (stage_name == "select" || stage_name == "count")
                    {
                        return Err(err(at, format!("column {label} is repeated")));
                    }
                    if let Some(emitted) = &emitted
                        && !emitted.contains(&label)
                    {
                        return Err(err(at, format!("unknown column {}", t.text)));
                    }
                    let span = (at - 1)..(at - 1 + t.text.chars().count());
                    let item = Spanned { value: c, span };
                    if stage_name == "sort" {
                        let desc = tokens[i].text.eq_ignore_ascii_case("desc")
                            && tokens[i].kind == Kind::Word;
                        if desc
                            || (tokens[i].text.eq_ignore_ascii_case("asc")
                                && tokens[i].kind == Kind::Word)
                        {
                            i += 1;
                        }
                        sorts.push(SortColumn {
                            column: item,
                            descending: desc,
                        });
                    } else {
                        columns.push(item);
                    }
                }
                if (stage_name == "select" || stage_name == "sort" || by)
                    && columns.is_empty()
                    && sorts.is_empty()
                {
                    return Err(err(token_col(&tokens[i], base), "expected a column"));
                }
                match stage_name.as_str() {
                    "select" => {
                        projected = true;
                        emitted = Some(columns.iter().map(|c| c.value.label()).collect());
                        Stage::Select(columns)
                    }
                    "count" => {
                        projected = true;
                        counted = true;
                        let mut labels: BTreeSet<_> =
                            columns.iter().map(|c| c.value.label()).collect();
                        labels.insert("count".into());
                        emitted = Some(labels);
                        Stage::Count(columns)
                    }
                    "distinct" => Stage::Distinct(columns),
                    _ => Stage::Sort(sorts),
                }
            }
            "limit" => {
                let n = take(&tokens, &mut i, base)?;
                let value = if n.kind == Kind::Word && n.text.bytes().all(|b| b.is_ascii_digit()) {
                    n.text
                        .parse::<usize>()
                        .ok()
                        .filter(|v| (1..=250_000).contains(v))
                } else {
                    None
                };
                Stage::Limit(value.ok_or_else(|| {
                    err(
                        token_col(n, base),
                        "limit takes a whole number from 1 to 250000",
                    )
                })?)
            }
            _ => {
                return Err(err(
                    stage_at,
                    hint(format!("unknown stage {}", word.text), &stage_name, &STAGES),
                ));
            }
        };
        let next = &tokens[i];
        if next.kind != Kind::End && !separator(next) {
            return Err(unexpected(next, base));
        }
        let end_byte = if next.kind == Kind::End {
            text.len()
        } else {
            pos + next.start
        };
        query.stages.push(Spanned {
            value: stage,
            span: (base + pipe.column - 1)..chars(text, end_byte),
        });
        pos = end_byte;
    }
    if query.stages.is_empty() {
        // The no-stage spelling and AST are exactly the public filter's.
        query.filter = match pack {
            Some(p) => filter::parse(text, p).map_err(|e| from_filter(e, 0))?,
            None => query.filter,
        };
        query.filter_span = 0..text.chars().count();
    }
    Ok(query)
}
