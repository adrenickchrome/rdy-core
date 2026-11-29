//! The card: an item as text (cd-W4XVS for one item, cd-2J1WR for a batch).
//!
//! # Layout
//!
//! Sections stand in this order, one blank line between them. A section with no content is left
//! out.
//!
//! 1. **First line.** The ref, two spaces, the title, and the item kind at the right edge.
//! 2. **Lead.** For an exception, `Beside <batch>, on its own: <words>.` Then, when the item has
//!    no summary, its `why` line. The summary does not repeat `why`.
//! 3. **Summary.** `Summary (<author>)` and the author's words, wrapped. The summary leads the
//!    card and the computed facts stand beside it (D-4PG9Y). Nothing computed can replace it.
//! 4. **In this batch.** One line for each decision of the batch (`members`).
//! 5. **Facts.** `Facts (computed)` and one named line for each fact, in the order the item holds
//!    them. The queue fills them in the closed order of the plan: Changes, Decisions, Supersedes,
//!    Re-affirms, Reversibility, Consequences, Change plan, Tensions, Coverage, Confidence, Base,
//!    Exceptions. A name as wide as the name column keeps two spaces before its value. The
//!    Re-affirms line shows its first [`REAFFIRMS_SHOWN`] decisions, then `and <k> more`; the
//!    item's JSON carries every one.
//! 6. **Options.** `Options`, then each option numbered, its label, `recommended` at the right
//!    of the recommended one, and what choosing it does. Below the recommended one stands
//!    `Why recommended: <reason>`, unless the reason is empty (D-D8FAB).
//!
//! The card never shows `raised_by`, `raised_at`, `age`, `blocking`, `card` or `card_hash`.
//!
//! # Content removal (D-CC90E, D-6B1W1, D-14SAY, D-EPK1Z)
//!
//! A version that carries removal requests (`removal`) shows one `Content removal` section for
//! each, by request hash, after the summary: the request and report hashes, the counts, the reason
//! class and reason, and the full warnings: copies, quotes and reuse always, quarantine when the
//! report the card names lists quarantine files (`Item::removal_reports`, by report hash), and
//! secret for the secret class. These lines are mandatory: the cut rule never removes them.
//! [`render_checked`] refuses a card whose report the item does not hold with
//! `E_REDACTION_STALE`, and a budget the lines do not fit with `E_REDACTION_BUDGET`; [`render`]
//! keeps them over any budget.
//!
//! # The cut rule
//!
//! `max_tokens` counts the card's UTF-8 bytes / 4, as briefings do (`brief.rs`). A card over the
//! budget loses lines from the bottom of Facts first, one at a time. When no fact is left it loses
//! the decision lines of the batch from the bottom. The ref line, the lead, the summary, the
//! options and the recommendation are never cut, so a card can stay over a very small budget.
//! A cut card says so: `(<n> facts cut; rdy_pending with a larger max_tokens shows them)`, and
//! the same for decisions.
//!
//! # The hash
//!
//! [`card_hash`] hashes the card as [`render`] gives it with [`CARD_MAX_TOKENS`]. It does not
//! depend on the budget an agent passed. A card with removal requests hashes
//! [`REMOVAL_CARD_DOMAIN`], that card's UTF-8 bytes, then the postcard bytes of its removal cards,
//! so the digest binds each request, the hash of its complete report and every count even where
//! the shown text is cut. A card with a plan binding (`Item::plan_binding`, O10) hashes
//! [`PLAN_CARD_DOMAIN`], the hash of that card's UTF-8 bytes, then the hash of the binding's
//! postcard bytes, so every member and reason is bound where the text leaves one out. Any other
//! card's hash is the hash of its text alone, as before.
//!
//! A card with check verdicts (`Item::check_verdicts`, D-JQD5X O13) wraps that digest: it hashes
//! [`CHECK_CARD_DOMAIN`], the digest above (32 bytes), then the digest of the sorted-key JSON
//! `{facts, options, check_verdicts}` (32 bytes), so every fact, option and verdict row is bound
//! where the rendered text cuts one. A card with no check metadata keeps its hash exactly.
//!
//! A presented approve card (`Item::assessment_binding`, D-SDSV2) wraps the digest above, its
//! inner hash ([`inner_card_hash`]): it hashes [`APPROVE_ASSESSMENT_DOMAIN`], the inner hash (32
//! bytes), then the object hash of the stored assessment it was drawn from (32 bytes). A fresh
//! assessment gives a new hash though the text is the same; an unrelated landing gives none.
//! The stored assessment holds the inner hash (`AssessmentCard.hash`), never this one.

use super::item::{ExceptionKind, Item, RemovalCard};
use super::queue::{REAFFIRMS_FACT, REAFFIRMS_SEPARATOR};
use crate::error::{
    RdyError, W_REDACTION_COPIES_MESSAGE, W_REDACTION_QUARANTINE_MESSAGE,
    W_REDACTION_QUOTES_MESSAGE, W_REDACTION_REUSE_MESSAGE, W_REDACTION_SECRET_MESSAGE,
    redaction_budget,
};
use crate::redaction::targets::reason_class_name;
use rdy_model::Hash;
use rdy_model::redaction::{ReasonClass, encode_into};
use rdy_store::StoreError;

/// The largest budget `rdy_pending` accepts, and the budget `card_hash` hashes at.
pub const CARD_MAX_TOKENS: usize = 20_000;
/// The budget a card gets when the caller passes none.
pub const CARD_DEFAULT_TOKENS: usize = 2_000;
/// The domain prefix of the hash of a card with removal requests.
pub const REMOVAL_CARD_DOMAIN: &[u8] = b"rdy-redaction-card-v1\0";
/// The domain prefix of the hash of a card with a plan binding (O10).
pub const PLAN_CARD_DOMAIN: &[u8] = b"rdy-plan-card-v1\0";
/// The domain prefix of the hash of a card with check verdicts (D-JQD5X, O13).
pub const CHECK_CARD_DOMAIN: &[u8] = b"rdy-check-card-1\0";
/// The domain prefix of the hash of a presented approve card bound to its assessment (D-SDSV2).
pub const APPROVE_ASSESSMENT_DOMAIN: &[u8] = b"rdy-approve-assessment-1\0";
/// The most decisions the text of the Re-affirms fact shows; JSON carries every one.
pub const REAFFIRMS_SHOWN: usize = 20;
/// The first line of each removal request's section.
pub const REMOVAL_HEADING: &str = "Content removal";
/// The line an approval of content removal adds to the approve option's consequences.
pub const REMOVAL_IRREVERSIBLE: &str = "Approved content removal cannot be undone.";

/// The width of the first line, the item kind at its right edge.
const HEADER_WIDTH: usize = 69;
/// The width a summary line wraps at, indent included.
const SUMMARY_WIDTH: usize = 70;
/// The width an option's text wraps at, indent included.
const OPTION_WIDTH: usize = 64;
/// The column the option labels pad to, so `recommended` lines up.
const LABEL_WIDTH: usize = 47;
/// The width of a fact name, so the values line up.
const NAME_WIDTH: usize = 16;

/// The card of `item`, cut to `max_tokens` by the rule in the module docs: the most facts that
/// fit with every decision line, else no fact and the most decision lines that fit. Once a cut
/// line stands, each line cut makes the card shorter (a line is longer than the digit a count
/// can gain), so the most that fit is found by bisection: a card of 100000 members is built a
/// few dozen times, not once per member.
pub fn render(item: &Item, max_tokens: usize) -> String {
    let (facts, members) = (item.facts.len(), item.members.len());
    let card = build(item, facts, members);
    if fits(&card, max_tokens) {
        return card;
    }
    if facts > 0 && fits(&build(item, 0, members), max_tokens) {
        let keep = most(facts - 1, |k| fits(&build(item, k, members), max_tokens));
        return build(item, keep, members);
    }
    if members > 0 && fits(&build(item, 0, 0), max_tokens) {
        let keep = most(members - 1, |k| fits(&build(item, 0, k), max_tokens));
        return build(item, 0, keep);
    }
    build(item, 0, 0)
}

/// The largest `k` in `0..=hi` for which `ok(k)` holds, where `ok(0)` holds and `ok` holds for
/// every count below one for which it holds.
fn most(hi: usize, ok: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, hi);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if ok(mid) { lo = mid } else { hi = mid - 1 }
    }
    lo
}

/// The card of `item` within `max_tokens`. A card with removal requests whose report the item
/// does not hold (`removal_reports`, by report hash) is `E_REDACTION_STALE`: its quarantine
/// warning cannot be decided. One whose mandatory lines do not fit is `E_REDACTION_BUDGET`,
/// never a card that hides them. Any other card is [`render`]'s, which may stay over a very
/// small budget as before.
pub fn render_checked(item: &Item, max_tokens: usize) -> Result<String, RdyError> {
    if removal_stale(item) {
        return Err(StoreError::RedactionStale.into());
    }
    let card = render(item, max_tokens);
    if item.removal.is_some() && !fits(&card, max_tokens) {
        return Err(redaction_budget());
    }
    Ok(card)
}

/// Whether `item` carries a removal request whose report it does not hold (`removal_reports`,
/// by report hash): a stale request, whose report the queue leaves out, or a card that names
/// another report. Its card is `E_REDACTION_STALE` ([`render_checked`]).
pub(crate) fn removal_stale(item: &Item) -> bool {
    let reports = &item.removal_reports;
    item.removal
        .iter()
        .flatten()
        .any(|c| !reports.contains_key(&c.report))
}

/// The hash of the card as it is presented: its [`inner_card_hash`], wrapped with the stored
/// assessment of a presented approve card (`Item::assessment_binding`, see the module docs).
pub fn card_hash(item: &Item) -> Hash {
    let inner = inner_card_hash(item);
    let Some(assessment) = item.assessment_binding else {
        return inner;
    };
    let mut bytes = Vec::with_capacity(APPROVE_ASSESSMENT_DOMAIN.len() + 64);
    bytes.extend_from_slice(APPROVE_ASSESSMENT_DOMAIN);
    bytes.extend_from_slice(&inner.0);
    bytes.extend_from_slice(&assessment.0);
    Hash::of(&bytes)
}

/// The hash of the card at [`CARD_MAX_TOKENS`] with no assessment binding; with removal
/// requests, the removal digest; with check verdicts, the check digest around it (see the module
/// docs). A stored assessment's card hash is this one.
pub fn inner_card_hash(item: &Item) -> Hash {
    let base = base_hash(item);
    if item.check_verdicts.is_empty() {
        return base;
    }
    // D-JQD5X, O13: every fact, option and verdict row, also those the rendered text cuts, as
    // sorted-key JSON (`serde_json::Value` maps keep their keys sorted)
    let rows = serde_json::json!({
        "facts": item.facts,
        "options": item.options,
        "check_verdicts": item.check_verdicts,
    });
    let json = serde_json::to_vec(&rows).unwrap_or_default();
    let mut bytes = Vec::with_capacity(CHECK_CARD_DOMAIN.len() + 64);
    bytes.extend_from_slice(CHECK_CARD_DOMAIN);
    bytes.extend_from_slice(&base.0);
    bytes.extend_from_slice(&Hash::of(&json).0);
    Hash::of(&bytes)
}

/// The hash of the card with no check metadata: the text's, the plan binding's or the removal
/// digest.
fn base_hash(item: &Item) -> Hash {
    let card = render(item, CARD_MAX_TOKENS);
    if let Some(binding) = &item.plan_binding {
        // O10: the rendered card's digest, then the digest of the complete binding, so every
        // member and reason is bound where the text leaves one out
        let mut bytes = Vec::with_capacity(PLAN_CARD_DOMAIN.len() + 64);
        bytes.extend_from_slice(PLAN_CARD_DOMAIN);
        bytes.extend_from_slice(&Hash::of(card.as_bytes()).0);
        bytes.extend_from_slice(&rdy_model::hash_of(binding).0);
        if let Some(removal) = &item.removal {
            bytes.extend_from_slice(&encoded(removal));
        }
        return Hash::of(&bytes);
    }
    let Some(removal) = &item.removal else {
        return Hash::of(card.as_bytes());
    };
    let encoded = encoded(removal);
    let mut bytes = Vec::with_capacity(REMOVAL_CARD_DOMAIN.len() + card.len() + encoded.len());
    bytes.extend_from_slice(REMOVAL_CARD_DOMAIN);
    bytes.extend_from_slice(card.as_bytes());
    bytes.extend_from_slice(&encoded);
    Hash::of(&bytes)
}

/// The postcard bytes of `cards`. The first buffer is an upper bound of their encoding: the list
/// length (at most 10 bytes), then for each card two 32-byte hashes, five varint counts (at most
/// 10 bytes each), the class (at most 5) and the reason with its length (at most 10 more), 129
/// bytes plus the reason. A larger buffer is tried only if that bound were ever wrong.
fn encoded(cards: &[RemovalCard]) -> Vec<u8> {
    let mut n = cards.iter().fold(16usize, |n, c| {
        n.saturating_add(129).saturating_add(c.reason.len())
    });
    loop {
        let mut buf = vec![0u8; n];
        if let Ok(used) = encode_into(cards, &mut buf) {
            let len = used.len();
            buf.truncate(len);
            return buf;
        }
        n = n.saturating_mul(2);
    }
}

fn fits(card: &str, max_tokens: usize) -> bool {
    card.len() / 4 <= max_tokens
}

/// The card with the first `keep_facts` facts and the first `keep_members` decision lines.
fn build(item: &Item, keep_facts: usize, keep_members: usize) -> String {
    let mut sections: Vec<Vec<String>> = vec![vec![header(item)]];
    let lead = lead(item);
    if !lead.is_empty() {
        sections.push(lead);
    }
    if let Some(summary) = item.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        let mut lines = vec![match item.summary_by.as_deref() {
            Some(by) => format!("Summary ({by})"),
            None => "Summary".to_string(),
        }];
        lines.extend(wrap(summary, "  ", SUMMARY_WIDTH));
        sections.push(lines);
    }
    for c in item.removal.iter().flatten() {
        sections.push(removal_lines(c, item.removal_reports.get(&c.report)));
    }
    if !item.members.is_empty() {
        let mut lines = vec!["In this batch".to_string()];
        lines.extend(
            item.members
                .iter()
                .take(keep_members)
                .map(|m| format!("  {}", m.trim().replace('\n', " "))),
        );
        if keep_members < item.members.len() {
            lines.push(cut_line(item.members.len() - keep_members, "decisions"));
        }
        sections.push(lines);
    }
    if !item.facts.is_empty() {
        let mut lines = vec!["Facts (computed)".to_string()];
        for f in item.facts.iter().take(keep_facts) {
            // a name as wide as the column keeps two spaces before its value
            let pad = NAME_WIDTH.saturating_sub(f.name.chars().count()).max(2);
            lines.push(format!(
                "  {}{}{}",
                f.name,
                " ".repeat(pad),
                one_line(&fact_text(&f.name, &f.value))
            ));
        }
        if keep_facts < item.facts.len() {
            lines.push(cut_line(item.facts.len() - keep_facts, "facts"));
        }
        sections.push(lines);
    }
    if !item.options.is_empty() {
        sections.push(options(item));
    }
    sections
        .into_iter()
        .map(|s| s.join("\n"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The mandatory lines of one removal request: never cut, one line each, warnings whole. The
/// quarantine warning follows the quarantine names of the report the card names (`quarantine`):
/// shown when it lists any, and when that report is unknown, so a card never hides it
/// ([`render_checked`] refuses such a card).
fn removal_lines(c: &RemovalCard, quarantine: Option<&Vec<String>>) -> Vec<String> {
    let mut lines = vec![
        REMOVAL_HEADING.to_string(),
        format!("  Request: {}", c.request),
        format!("  Report: {}", c.report),
        format!(
            "  Versions: {}; blobs: {}; shared blobs: {}.",
            c.versions, c.blobs, c.shared_blobs
        ),
        format!("  Payloads: {}; bytes: {}.", c.payloads, c.bytes),
        format!("  Reason class: {}.", reason_class_name(c.reason_class)),
        format!("  Reason: {}", one_line(&c.reason)),
    ];
    let mut warnings = vec![
        W_REDACTION_COPIES_MESSAGE,
        W_REDACTION_QUOTES_MESSAGE,
        W_REDACTION_REUSE_MESSAGE,
    ];
    if quarantine.is_none_or(|names| !names.is_empty()) {
        warnings.push(W_REDACTION_QUARANTINE_MESSAGE);
    }
    if c.reason_class == ReasonClass::Secret {
        warnings.push(W_REDACTION_SECRET_MESSAGE);
    }
    lines.extend(warnings.into_iter().map(|w| format!("  {w}")));
    lines
}

/// The first line: `<ref>  <title>`, then the kind at the right edge (two spaces apart at least).
fn header(item: &Item) -> String {
    let left = format!("{}  {}", one_line(&item.r#ref), one_line(&item.title));
    let kind = item.kind.word();
    let used = left.chars().count() + kind.len();
    let gap = HEADER_WIDTH.saturating_sub(used).max(2);
    format!("{left}{}{kind}", " ".repeat(gap))
}

/// What the card says before the summary: where an exception stands, and `why` when no summary
/// says it.
fn lead(item: &Item) -> Vec<String> {
    let mut lines = Vec::new();
    match (item.batch.as_deref(), item.exception) {
        (Some(batch), Some(kind)) => {
            lines.push(format!(
                "Beside {batch}, on its own: {}.",
                exception_words(kind)
            ));
        }
        (None, Some(kind)) => lines.push(format!("On its own: {}.", exception_words(kind))),
        (Some(batch), None) => lines.push(format!("Beside {batch}.")),
        (None, None) => {}
    }
    let has_summary = item
        .summary
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if !has_summary && !item.why.trim().is_empty() {
        lines.extend(wrap(&item.why, "", SUMMARY_WIDTH));
    }
    lines
}

/// The plain words of an exception kind. The match is exhaustive: a new kind fails to compile
/// until its text stands here.
fn exception_words(kind: ExceptionKind) -> &'static str {
    match kind {
        ExceptionKind::Against => "it goes against an earlier decision",
        ExceptionKind::OneWay => "it is one_way",
        ExceptionKind::Unapplied => "no content applies it",
        ExceptionKind::NotRecommended => "it is not recommended",
        ExceptionKind::BlockingTension => "a blocking tension involves it",
        ExceptionKind::ReaffirmOneWay => "it re-affirms a one_way decision",
        ExceptionKind::Deviation => "it departs from cited or external content",
    }
}

fn options(item: &Item) -> Vec<String> {
    let mut lines = vec!["Options".to_string()];
    for (i, o) in item.options.iter().enumerate() {
        let label = one_line(&o.label);
        let prefix = format!("  {}. ", i + 1);
        match &o.recommended {
            Some(_) => {
                let pad = LABEL_WIDTH.saturating_sub(label.chars().count()).max(2);
                lines.push(format!("{prefix}{label}{}recommended", " ".repeat(pad)));
            }
            None => lines.push(format!("{prefix}{label}")),
        }
        for c in &o.consequences {
            lines.extend(wrap(c, "     ", OPTION_WIDTH));
        }
        if let Some(rec) = &o.recommended {
            let reason = rec.reason();
            if !reason.is_empty() {
                lines.extend(wrap(
                    &format!("Why recommended: {reason}"),
                    "     ",
                    OPTION_WIDTH,
                ));
            }
        }
    }
    lines
}

/// The text a fact shows: its value, but the Re-affirms fact shows its first
/// [`REAFFIRMS_SHOWN`] decisions, then `and <k> more`.
fn fact_text(name: &str, value: &str) -> String {
    if name != REAFFIRMS_FACT {
        return value.to_string();
    }
    let each: Vec<&str> = value.split(REAFFIRMS_SEPARATOR).collect();
    if each.len() <= REAFFIRMS_SHOWN {
        return value.to_string();
    }
    let more = each.len() - REAFFIRMS_SHOWN;
    format!(
        "{}{REAFFIRMS_SEPARATOR}and {more} more",
        each[..REAFFIRMS_SHOWN].join(REAFFIRMS_SEPARATOR)
    )
}

fn cut_line(n: usize, what: &str) -> String {
    format!("  ({n} {what} cut; rdy_pending with a larger max_tokens shows them)")
}

/// `text` with every run of white space as one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` as lines of at most `width` characters, indent included. A paragraph break stays as an
/// empty line. A word longer than the line stands alone.
fn wrap(text: &str, indent: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for para in text.trim().split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            if line.is_empty() {
                line = format!("{indent}{word}");
            } else if line.chars().count() + 1 + word.chars().count() <= width {
                line.push(' ');
                line.push_str(word);
            } else {
                lines.push(std::mem::take(&mut line));
                line = format!("{indent}{word}");
            }
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::item::{ExceptionKind, Fact, ItemKind, ItemOption, Recommended, age};
    use super::*;
    use crate::error::E_BAD_INPUT;
    use std::collections::BTreeMap;
    use std::str::FromStr;

    const SUMMARY: &str = "Lets a visitor read a shared doc without an account. Adds one decision on access and updates Getting started and Sharing.";

    fn option(id: &str, label: &str, consequences: &[&str], rec: Option<&str>) -> ItemOption {
        ItemOption {
            id: id.to_string(),
            label: label.to_string(),
            consequences: consequences.iter().map(|c| c.to_string()).collect(),
            recommended: rec.map(Recommended::new),
        }
    }

    fn fact(name: &'static str, value: &str) -> Fact {
        Fact {
            name: name.into(),
            value: value.to_string(),
        }
    }

    fn item(kind: ItemKind, r#ref: &str, title: &str) -> Item {
        Item {
            r#ref: r#ref.to_string(),
            kind,
            title: title.to_string(),
            why: String::new(),
            blocking: false,
            summary: None,
            summary_by: None,
            facts: Vec::new(),
            members: Vec::new(),
            options: Vec::new(),
            raised_by: "agent:planner".to_string(),
            raised_at: "2026-10-12T03:04:20Z".to_string(),
            age: "today".to_string(),
            batch: None,
            exception: None,
            card: String::new(),
            card_hash: String::new(),
            removal: None,
            removal_reports: BTreeMap::new(),
            plan_binding: None,
            check_verdicts: vec![],
            exceptions: None,
            base_status: None,
            answered: None,
            assessment_binding: None,
        }
    }

    /// The approve item of cd-W4XVS, with the facts of the plan's closed list (O25) and the
    /// wording of C7.
    fn guest_mode() -> Item {
        let mut i = item(ItemKind::Approve, "P-7f3a@2", "Guest mode");
        i.why = "ready to land: 3 changes".to_string();
        i.summary = Some(SUMMARY.to_string());
        i.summary_by = Some("agent:planner".to_string());
        i.facts = vec![
            fact("Changes", "2 docs, 3 blocks"),
            fact(
                "Decisions",
                "1 new: D-0931 \"Guest readers need no account\"",
            ),
            fact("Supersedes", "none"),
            fact("Re-affirms", "none"),
            fact("Reversibility", "two_way, declared by the proposer"),
            fact("Consequences", "4 returned"),
            fact("Change plan", "2 open, 1 closed, 0 deferred"),
            fact(
                "Tensions",
                "0 blocking, 1 advisory, answers not recorded yet",
            ),
            fact("Coverage", "81% \u{2192} 84%"),
            fact("Confidence", "high"),
            fact("Base", "canon at L-2210"),
            fact("Exceptions", "none"),
        ];
        i.options = vec![
            option(
                "approve",
                "Approve P-7f3a@2 and confirm D-0931",
                &["Lands the proposal in canon."],
                Some(crate::pending::APPROVE_REASON),
            ),
            option(
                "reject",
                "Reject",
                &["Returns the proposal to its view. Canon does not change."],
                None,
            ),
            option(
                "later",
                "Later",
                &["Hides this card until the chat session changes."],
                None,
            ),
        ];
        i
    }

    fn batch() -> Item {
        let mut i = guest_mode();
        i.members = vec![
            "D-0931  Guest readers need no account".to_string(),
            "D-0932  Link holders may tick items, not edit them".to_string(),
            "D-0933  Guest links expire after 30 days".to_string(),
        ];
        i
    }

    fn exception() -> Item {
        let mut i = item(
            ItemKind::Confirm,
            "D-0934@3c1f9a",
            "Sync needs an email address",
        );
        i.why = "Goes against your decision \"No accounts\". Not recommended without a look."
            .to_string();
        i.batch = Some("P-7f3a@2".to_string());
        i.exception = Some(ExceptionKind::Against);
        i.options = vec![
            option(
                "confirm",
                "Confirm",
                &["Lets the batch land with this decision."],
                None,
            ),
            option(
                "reject",
                "Reject",
                &["The batch waits until its author drops or revises this decision."],
                Some("it goes against D-0210"),
            ),
            option(
                "later",
                "Later",
                &["Hides this card until the chat session changes."],
                None,
            ),
        ];
        i
    }

    const GUEST_MODE_CARD: &str = "\
P-7f3a@2  Guest mode                                          approve

Summary (agent:planner)
  Lets a visitor read a shared doc without an account. Adds one
  decision on access and updates Getting started and Sharing.

Facts (computed)
  Changes         2 docs, 3 blocks
  Decisions       1 new: D-0931 \"Guest readers need no account\"
  Supersedes      none
  Re-affirms      none
  Reversibility   two_way, declared by the proposer
  Consequences    4 returned
  Change plan     2 open, 1 closed, 0 deferred
  Tensions        0 blocking, 1 advisory, answers not recorded yet
  Coverage        81% \u{2192} 84%
  Confidence      high
  Base            canon at L-2210
  Exceptions      none

Options
  1. Approve P-7f3a@2 and confirm D-0931            recommended
     Lands the proposal in canon.
     Why recommended: its checks pass and nothing blocks it
  2. Reject
     Returns the proposal to its view. Canon does not change.
  3. Later
     Hides this card until the chat session changes.";

    #[test]
    fn di4_an_approve_card_matches_the_documented_layout() {
        // D-D8FAB: the approve option's computed reason now stands under it as Why recommended.
        assert_eq!(render(&guest_mode(), CARD_DEFAULT_TOKENS), GUEST_MODE_CARD);
    }

    #[test]
    fn di4_a_batch_lists_its_decisions_and_names_its_exceptions() {
        let card = render(&batch(), CARD_DEFAULT_TOKENS);
        let want = "\
In this batch
  D-0931  Guest readers need no account
  D-0932  Link holders may tick items, not edit them
  D-0933  Guest links expire after 30 days";
        assert!(card.contains(want), "{card}");
        let ex = render(&exception(), CARD_DEFAULT_TOKENS);
        let want = "\
D-0934@3c1f9a  Sync needs an email address                    confirm

Beside P-7f3a@2, on its own: it goes against an earlier decision.
Goes against your decision \"No accounts\". Not recommended without a
look.

Options
  1. Confirm
     Lets the batch land with this decision.
  2. Reject                                         recommended
     The batch waits until its author drops or revises this
     decision.
     Why recommended: it goes against D-0210
  3. Later
     Hides this card until the chat session changes.";
        assert_eq!(ex, want);
    }

    #[test]
    fn di4_the_summary_comes_first_and_facts_beside_it() {
        let card = render(&batch(), CARD_DEFAULT_TOKENS);
        let at = |needle: &str| {
            card.find(needle)
                .unwrap_or_else(|| panic!("{needle}\n{card}"))
        };
        assert!(card.starts_with("P-7f3a@2  Guest mode"));
        assert!(at("P-7f3a@2  Guest mode") < at("Summary (agent:planner)"));
        assert!(at("Summary (agent:planner)") < at("In this batch"));
        assert!(at("Summary (agent:planner)") < at("Facts (computed)"));
        assert!(at("Facts (computed)") < at("Options"));
        // The author's words stand as written, not replaced by a computed line.
        assert!(card.contains("Lets a visitor read a shared doc without an account."));
        // With no summary, `why` stands where it would be.
        let mut no_summary = guest_mode();
        no_summary.summary = None;
        let card = render(&no_summary, CARD_DEFAULT_TOKENS);
        assert!(!card.contains("Summary"), "{card}");
        assert!(card.contains("ready to land: 3 changes"), "{card}");
        assert!(!render(&guest_mode(), CARD_DEFAULT_TOKENS).contains("ready to land"));
    }

    #[test]
    fn di4_a_small_budget_cuts_facts_first_and_says_so() {
        let full = render(&batch(), CARD_MAX_TOKENS);
        let budget = full.len() / 4 - 20;
        let card = render(&batch(), budget);
        assert!(card.len() / 4 <= budget, "{card}");
        assert!(
            card.contains("  Changes         2 docs, 3 blocks"),
            "{card}"
        );
        assert!(!card.contains("Exceptions      none"), "{card}");
        let line = card
            .lines()
            .find(|l| l.contains("facts cut"))
            .expect("a cut line");
        assert!(line.ends_with("facts cut; rdy_pending with a larger max_tokens shows them)"));
        // The facts that stay are the first ones; the cut ones are the bottom ones.
        let cut: usize = line
            .trim()
            .trim_start_matches('(')
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let shown = card
            .lines()
            .filter(|l| {
                l.starts_with("  ")
                    && l.contains("  ")
                    && [
                        "Changes",
                        "Decisions",
                        "Supersedes",
                        "Re-affirms",
                        "Reversibility",
                        "Consequences",
                        "Change plan",
                        "Tensions",
                        "Coverage",
                        "Confidence",
                        "Base",
                        "Exceptions",
                    ]
                    .iter()
                    .any(|n| l.trim_start().starts_with(n))
            })
            .count();
        assert_eq!(shown + cut, 12, "{card}");
        // The decision lines stay while facts are enough to cut.
        assert!(
            card.contains("  D-0933  Guest links expire after 30 days"),
            "{card}"
        );
        assert!(!card.contains("decisions cut"), "{card}");
    }

    #[test]
    fn di4_the_options_and_recommendation_are_never_cut() {
        for max in [0, 1, 50] {
            let card = render(&batch(), max);
            assert!(card.starts_with("P-7f3a@2  Guest mode"), "{card}");
            assert!(card.contains("Summary (agent:planner)"), "{card}");
            assert!(
                card.contains("  1. Approve P-7f3a@2 and confirm D-0931            recommended"),
                "{card}"
            );
            assert!(card.contains("  2. Reject"), "{card}");
            assert!(card.contains("  3. Later"), "{card}");
            assert!(card.contains("Lands the proposal in canon."), "{card}");
            assert!(
                card.contains("(12 facts cut; rdy_pending with a larger max_tokens shows them)"),
                "{card}"
            );
            assert!(
                card.contains("(3 decisions cut; rdy_pending with a larger max_tokens shows them)"),
                "{card}"
            );
        }
        // An exception keeps its place and its reason.
        let card = render(&exception(), 0);
        assert!(card.contains("Beside P-7f3a@2, on its own"), "{card}");
        assert!(
            card.contains("Why recommended: it goes against D-0210"),
            "{card}"
        );
    }

    #[test]
    fn di4_the_card_hash_ignores_the_budget() {
        let i = batch();
        let h = card_hash(&i);
        assert_eq!(h, Hash::of(render(&i, CARD_MAX_TOKENS).as_bytes()));
        // A small budget changes the card the agent sees, never the hash it binds to.
        assert_ne!(render(&i, 10), render(&i, CARD_MAX_TOKENS));
        assert_eq!(h, card_hash(&i));
        // The stored `card` and `card_hash` fields are not inputs.
        let mut stored = i.clone();
        stored.card = render(&i, 10);
        stored.card_hash = "anything".to_string();
        assert_eq!(card_hash(&stored), h);
        // Any shown word is.
        let mut changed = i.clone();
        changed.facts[0].value = "3 docs, 3 blocks".to_string();
        assert_ne!(card_hash(&changed), h);
    }

    #[test]
    fn di4_the_same_item_gives_the_same_card() {
        let a = render(&batch(), CARD_DEFAULT_TOKENS);
        let b = render(&batch().clone(), CARD_DEFAULT_TOKENS);
        assert_eq!(a, b);
        assert_eq!(card_hash(&batch()), card_hash(&batch()));
    }

    #[test]
    fn di4_every_exception_kind_has_card_text() {
        assert_eq!(ExceptionKind::ALL.len(), 7);
        for kind in ExceptionKind::ALL {
            let mut i = exception();
            i.exception = Some(kind);
            let card = render(&i, CARD_DEFAULT_TOKENS);
            let words = exception_words(kind);
            assert!(!words.trim().is_empty(), "{kind:?}");
            assert!(
                card.contains(&format!("Beside P-7f3a@2, on its own: {words}.")),
                "{card}"
            );
            // The name on the wire parses back to the kind.
            assert_eq!(ExceptionKind::from_str(kind.name()).unwrap(), kind);
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::json!(kind.name())
            );
        }
        let names: Vec<&str> = ExceptionKind::ALL.iter().map(|k| k.name()).collect();
        assert_eq!(
            names,
            [
                "against",
                "one_way",
                "unapplied",
                "not_recommended",
                "blocking_tension",
                "reaffirm_one_way",
                "deviation"
            ]
        );
    }

    #[test]
    fn di4_an_unknown_exception_kind_is_refused_at_parse() {
        let e = ExceptionKind::from_str("sideways").unwrap_err();
        assert_eq!(e.code, E_BAD_INPUT);
        assert_eq!(e.message, "unknown exception kind sideways");
        assert_eq!(
            e.fix,
            "use one of: against, one_way, unapplied, not_recommended, blocking_tension, reaffirm_one_way, deviation"
        );
        // The wire (serde) refuses it too, and never makes a kind of it.
        assert!(serde_json::from_str::<ExceptionKind>("\"sideways\"").is_err());
        assert_eq!(
            serde_json::from_str::<ExceptionKind>("\"one_way\"").unwrap(),
            ExceptionKind::OneWay
        );
        // Names are exact: no case folding, no padding.
        assert!(ExceptionKind::from_str("Against").is_err());
        assert!(ExceptionKind::from_str(" against").is_err());
    }

    #[test]
    fn di4_age_reads_in_plain_words() {
        const DAY: i64 = 86_400_000;
        let now = 100 * DAY;
        assert_eq!(age(now, now), "today");
        assert_eq!(age(now - DAY + 1, now), "today");
        assert_eq!(age(now - DAY, now), "1 day");
        assert_eq!(age(now - 2 * DAY, now), "2 days");
        assert_eq!(age(now - 13 * DAY, now), "13 days");
        assert_eq!(age(now - 14 * DAY, now), "2 weeks");
        assert_eq!(age(now - 29 * DAY, now), "4 weeks");
        // A time ahead of now is today.
        assert_eq!(age(now + 5 * DAY, now), "today");
    }

    /// The cut by one line at a time that `render` gave before Task 16 bisected it.
    fn render_line_by_line(item: &Item, max_tokens: usize) -> String {
        let mut facts = item.facts.len();
        let mut members = item.members.len();
        let mut card = build(item, facts, members);
        if fits(&card, max_tokens) {
            return card;
        }
        while facts > 0 {
            facts -= 1;
            card = build(item, facts, members);
            if fits(&card, max_tokens) {
                return card;
            }
        }
        while members > 0 {
            members -= 1;
            card = build(item, facts, members);
            if fits(&card, max_tokens) {
                return card;
            }
        }
        card
    }

    #[test]
    fn cp16_the_bisected_cut_is_the_line_by_line_cut() {
        let mut i = item(
            ItemKind::Reaffirm,
            "reaffirm:c-00001@0123456789ab",
            "Re-affirm after A",
        );
        i.summary = Some("Re-affirm the listed decisions after c-00001.".into());
        i.facts = (0..12)
            .map(|n| fact("Cause", &format!("value {n} {}", "x".repeat(n * 7))))
            .collect();
        i.members = (0..700)
            .map(|n| format!("D-{n:05}  {}", "t".repeat(n % 40)))
            .collect();
        i.options = vec![
            option("o1", "They still hold", &["Lands them."], None),
            option("o2", "Keep them suspect", &["Keeps them."], None),
        ];
        for max in [0, 1, 50, 120, 300, 600, 1_000, 2_000, 5_000, 9_000, 20_000] {
            assert_eq!(
                render(&i, max),
                render_line_by_line(&i, max),
                "budget {max}"
            );
        }
        let mut few = i.clone();
        few.members.truncate(3);
        for max in [0, 60, 100, 140, 200, 2_000] {
            assert_eq!(
                render(&few, max),
                render_line_by_line(&few, max),
                "budget {max}"
            );
        }
        few.facts.clear();
        for max in [0, 60, 100, 2_000] {
            assert_eq!(
                render(&few, max),
                render_line_by_line(&few, max),
                "budget {max}"
            );
        }
    }
}
