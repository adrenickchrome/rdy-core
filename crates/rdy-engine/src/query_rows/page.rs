//! Complete value rows and cursor paging; identity is separate from displayed values.
use super::{QueryRow, RowResult};
use crate::cursor;
use crate::error::{E_BAD_INPUT, E_LIMIT, E_PAGE_STALE, PAGE_STALE_FIX, RdyError};
use crate::filter::bad_page;
use crate::{ReadState, Scope};
use rdy_model::Hash;
use serde::Serialize;
use serde_json::Value;

const TOOL: &str = "rdy_query";
const BUDGET_FIX: &str = "increase max_tokens";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueryRowsReply {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    pub steps: usize,
}

fn bytes(value: &impl Serialize) -> usize {
    serde_json::to_vec(value)
        .expect("JSON reply serializes")
        .len()
}

fn add_bytes(hasher: &mut blake3::Hasher, data: &[u8]) {
    hasher.update(&(data.len() as u64).to_le_bytes());
    hasher.update(data);
}

/// Neither the row's emitted values nor the budget/steps participate in this digest.
fn rows_token(text: &str, scope: &str, rows: &[QueryRow]) -> Hash {
    let mut hash = blake3::Hasher::new();
    add_bytes(&mut hash, b"rdy-query-rows-1");
    add_bytes(&mut hash, text.as_bytes());
    add_bytes(&mut hash, scope.as_bytes());
    add_bytes(&mut hash, &(rows.len() as u64).to_le_bytes());
    for row in rows {
        let groups: &[Vec<super::Binding>] = &row.contributors;
        if groups.is_empty() {
            add_bytes(&mut hash, &(1_u64).to_le_bytes());
            identity(&mut hash, &row.bindings);
        } else {
            add_bytes(&mut hash, &(groups.len() as u64).to_le_bytes());
            for bindings in groups {
                identity(&mut hash, bindings);
            }
        }
    }
    Hash(*hash.finalize().as_bytes())
}
fn identity(hash: &mut blake3::Hasher, bindings: &[super::Binding]) {
    add_bytes(hash, &(bindings.len() as u64).to_le_bytes());
    for binding in bindings {
        add_bytes(hash, binding.name.as_bytes());
        add_bytes(hash, binding.id.as_str().as_bytes());
        add_bytes(hash, &[binding.depth]);
        add_bytes(hash, &(binding.via.len() as u64).to_le_bytes());
        for id in &binding.via {
            add_bytes(hash, id.as_str().as_bytes());
        }
    }
}

fn reply(result: &RowResult, rows: Vec<Vec<Value>>, next: Option<String>) -> QueryRowsReply {
    QueryRowsReply {
        columns: result.columns.clone(),
        rows,
        total: result.rows.len(),
        next,
        steps: result.steps,
    }
}

fn page_rows(
    result: RowResult,
    text: &str,
    scope_text: &str,
    cursor_text: Option<(Hash, usize)>,
    max_tokens: usize,
) -> Result<QueryRowsReply, RdyError> {
    let token = rows_token(text, scope_text, &result.rows);
    let total = result.rows.len();
    let start = match cursor_text {
        None => 0,
        Some((other, _)) if other != token => {
            return Err(RdyError::new(
                E_PAGE_STALE,
                "the matches behind this page changed since the first page, or the query differs",
                PAGE_STALE_FIX,
            ));
        }
        Some((_, offset)) if offset >= total => return Err(bad_page(TOOL)),
        Some((_, offset)) => offset,
    };
    let fits = |len: usize| len / 4 <= max_tokens;
    let fixed = bytes(&reply(&result, Vec::new(), None));
    let with_next = bytes(&reply(
        &result,
        Vec::new(),
        Some(cursor::make(&token, total)),
    ));
    let mut rows: Vec<&QueryRow> = Vec::new();
    let mut joined = 0usize;
    let mut fit_with_next = 0;
    let mut whole = fits(fixed);
    for row in &result.rows[start..] {
        let size = bytes(&row.values) + usize::from(!rows.is_empty());
        let next_len = joined.saturating_add(size);
        if !fits(fixed.saturating_add(next_len)) {
            whole = false;
            break;
        }
        if fits(with_next.saturating_add(next_len)) {
            fit_with_next = rows.len() + 1;
        }
        rows.push(row);
        joined = next_len;
    }
    if whole {
        return Ok(reply(&result, materialize(&rows), None));
    }
    if !fits(with_next) {
        return Err(RdyError::new(
            E_LIMIT,
            "the token budget cannot hold the reply metadata",
            BUDGET_FIX,
        ));
    }
    if fit_with_next == 0 {
        return Err(RdyError::new(
            E_LIMIT,
            "the token budget cannot hold one row",
            BUDGET_FIX,
        ));
    }
    rows.truncate(fit_with_next);
    Ok(reply(
        &result,
        materialize(&rows),
        Some(cursor::make(&token, start + fit_with_next)),
    ))
}

fn materialize(rows: &[&QueryRow]) -> Vec<Vec<Value>> {
    rows.iter()
        .map(|row| row.values.iter().map(|v| (**v).clone()).collect())
        .collect()
}

impl ReadState {
    /// Whole query rows at one captured scope.
    pub fn query_rows(&self, scope: &Scope, text: &str) -> Result<QueryRowsReply, RdyError> {
        let query = rdy_schema::query::parse(text, self.pack())
            .map_err(|e| RdyError::new(E_BAD_INPUT, e.to_string(), e.fix()))?;
        let result = self.evaluate_query_rows(scope, &query)?;
        let rows = materialize(&result.rows.iter().collect::<Vec<_>>());
        Ok(reply(&result, rows, None))
    }

    /// Page whole rows with the filter cursor grammar and an independent identity domain.
    pub fn query_rows_page(
        &self,
        scope: &Scope,
        scope_text: &str,
        text: &str,
        page: Option<&str>,
        max_tokens: usize,
    ) -> Result<QueryRowsReply, RdyError> {
        let query = rdy_schema::query::parse(text, self.pack())
            .map_err(|e| RdyError::new(E_BAD_INPUT, e.to_string(), e.fix()))?;
        let cursor = page.map(|p| cursor::parse(p, TOOL)).transpose()?;
        let result = self.evaluate_query_rows(scope, &query)?;
        page_rows(result, text, scope_text, cursor, max_tokens)
    }
}
