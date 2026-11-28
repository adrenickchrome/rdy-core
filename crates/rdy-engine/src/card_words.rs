//! The authored words of a decision or question card (FW-I1, D-JV6Z8): a plain title, a one-line
//! why, the option labels and the recommendation's reason. They are block fields, written when
//! the item is raised. This lint checks that they are present and short. Every issue is a
//! warning: it never refuses a write.

use rdy_model::{BlockId, FieldValue, decision};
use rdy_schema::{Issue, Severity};
use std::collections::BTreeMap;

/// The fields of one block.
pub type Fields = BTreeMap<String, FieldValue>;

/// The most characters a card title holds.
pub const TITLE_MAX: usize = 80;
/// The most characters a card's one-line why holds.
pub const WHY_MAX: usize = 160;
/// The most characters one option label holds.
pub const LABEL_MAX: usize = 60;
/// The most characters a recommendation's reason holds.
pub const REASON_MAX: usize = 200;

/// The code of every card-words issue.
pub const W_CARD_WORDS: &str = "W_CARD_WORDS";

fn warn(id: &BlockId, message: String, fix: String) -> Issue {
    Issue {
        severity: Severity::Warning,
        code: W_CARD_WORDS,
        block: Some(id.clone()),
        message,
        fix,
    }
}

fn text<'a>(fields: &'a Fields, name: &str) -> Option<&'a str> {
    fields
        .get(name)
        .and_then(FieldValue::as_str)
        .filter(|s| !s.trim().is_empty())
}

/// The card-words issues of block `id`, a `block_type` with `fields`; empty for any type but a
/// decision or a question. The list is closed: no other case is an issue.
pub fn card_words_issues(
    id: &BlockId,
    block_type: &str,
    fields: &Fields,
    body: &str,
) -> Vec<Issue> {
    let question = block_type == decision::QUESTION;
    if !question && block_type != decision::DECISION {
        return vec![];
    }
    let mut out = vec![];
    match text(fields, "title") {
        None => out.push(warn(
            id,
            format!("{id} has no card title"),
            format!("add a plain-words title of {TITLE_MAX} characters or fewer"),
        )),
        Some(t) => too_long(id, "title", t, TITLE_MAX, &mut out),
    }
    match text(fields, "why") {
        None => out.push(warn(
            id,
            format!("{id} has no card why"),
            "add one line on why a person must answer it".to_string(),
        )),
        Some(t) => too_long(id, "why", t, WHY_MAX, &mut out),
    }
    let recommended;
    if question {
        // Every entry of the list counts; a non-string entry is refused by the question schema.
        let entries: &[FieldValue] = match fields.get("options") {
            Some(FieldValue::List(items)) => items,
            _ => &[],
        };
        let options: Vec<&str> = entries.iter().filter_map(FieldValue::as_str).collect();
        if fields.contains_key("options") && !(2..=4).contains(&entries.len()) {
            out.push(warn(
                id,
                format!("{id} has {} options", entries.len()),
                "give two to four options".to_string(),
            ));
        }
        for o in &options {
            too_long(id, "options", o, LABEL_MAX, &mut out);
        }
        // A stored recommendation, even a blank one, is a recommendation.
        recommended = fields.get("recommended").and_then(FieldValue::as_str);
        if let Some(r) = recommended
            && !options.contains(&r)
        {
            out.push(warn(
                id,
                format!("{id} recommends an option it does not list"),
                "set recommended to one of the options".to_string(),
            ));
        }
    } else {
        recommended = fields.get("recommend").and_then(FieldValue::as_str);
    }
    match text(fields, "recommend_reason") {
        None if recommended.is_some() => out.push(warn(
            id,
            format!("{id} recommends without a reason"),
            "add recommend_reason in one line".to_string(),
        )),
        None => {}
        Some(t) => too_long(id, "recommend_reason", t, REASON_MAX, &mut out),
    }
    // D-JXBMC: a decision's body starts after its statement, not with it
    if !question
        && fields
            .get("statement")
            .and_then(FieldValue::as_str)
            .is_some_and(|statement| repeats_statement(statement, body))
    {
        out.push(warn(
            id,
            format!("{id}'s body starts with its statement"),
            "start the body after the statement, for example at Reason:".to_string(),
        ));
    }
    out
}

/// The first nonblank paragraph of `body`: from its first nonblank line up to the first blank
/// line after it. A line break is `\n`, with or without a `\r` before it. Borrowed; empty when
/// the body has no nonblank line.
fn first_paragraph(body: &str) -> &str {
    let mut start = None;
    let mut at = 0;
    for line in body.split('\n') {
        let blank = line.trim().is_empty();
        match (start, blank) {
            (None, false) => start = Some(at),
            (Some(s), true) => return &body[s..at],
            _ => {}
        }
        at += line.len() + 1;
    }
    start.map_or("", |s| &body[s..])
}

/// Whether the first paragraph of `body` equals `statement`, or starts with all of it followed
/// by a character that is neither alphanumeric nor `_`; both trimmed, compared in Rust Unicode
/// lowercase. No text is allocated. An empty statement or paragraph never repeats.
fn repeats_statement(statement: &str, body: &str) -> bool {
    let (statement, para) = (statement.trim(), first_paragraph(body).trim());
    if statement.is_empty() || para.is_empty() {
        return false;
    }
    let mut p = para.chars().flat_map(char::to_lowercase);
    for c in statement.chars().flat_map(char::to_lowercase) {
        if p.next() != Some(c) {
            return false;
        }
    }
    p.next().is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
}

fn too_long(id: &BlockId, field: &str, value: &str, max: usize, out: &mut Vec<Issue>) {
    if value.chars().count() > max {
        out.push(warn(
            id,
            format!("{id}: {field} is longer than {max} characters"),
            format!("shorten {field} to {max} characters or fewer"),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{first_paragraph, repeats_statement};

    #[test]
    fn r617_an_empty_statement_or_paragraph_never_repeats() {
        assert!(!repeats_statement("", "Anything"));
        assert!(!repeats_statement("  ", ""));
        assert!(!repeats_statement("A statement", " \n \n"));
        assert!(repeats_statement("A statement", "a STATEMENT, then more"));
        assert!(!repeats_statement("A statement", "A statement_more"));
        assert_eq!(
            first_paragraph("\n\nfirst\r\nstill\r\n\r\nsecond"),
            "first\r\nstill\r\n"
        );
    }
}
