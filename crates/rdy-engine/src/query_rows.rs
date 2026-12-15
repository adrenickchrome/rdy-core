//! Pure, bounded row evaluation over one captured filter context.
use crate::diff::reading_order;
use crate::error::{E_BAD_INPUT, E_LIMIT, RdyError};
use crate::filter::FilterContext;
use crate::query::compact_summary;
use rdy_model::BlockId;
use rdy_schema::filter::{Dir, Expr, Field, LinkKind};
use rdy_schema::query::{Column, Query, SortColumn, Spanned, Stage};
use serde::Serialize;
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Deref;
use std::sync::Arc;

pub const MAX_STEPS: usize = 4_000_000;
mod page;
pub use page::QueryRowsReply;
pub const MAX_ROWS: usize = 250_000;
const FIX: &str = "narrow the first filter, follow fewer hops, or limit rows before a follow";

/// The sole source of a query request. A filter keeps its released reply path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryInput<'a> {
    Filter(&'a str),
    Query(&'a str),
}

impl<'a> QueryInput<'a> {
    /// Select the mode before scope resolution; empty strings remain parser inputs.
    pub fn from_options(filter: Option<&'a str>, query: Option<&'a str>) -> Result<Self, RdyError> {
        match (filter, query) {
            (Some(filter), None) => Ok(Self::Filter(filter)),
            (None, Some(query)) => Ok(Self::Query(query)),
            (filter, query) => Err(RdyError::new(
                E_BAD_INPUT,
                if filter.is_some() && query.is_some() {
                    "give filter or query, not both"
                } else {
                    "rdy_query needs filter or query"
                },
                "pass filter to select blocks, or query to get rows",
            )),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct QueryBudget {
    pub steps: usize,
    stage: usize,
}
impl QueryBudget {
    pub fn stage(&self) -> usize {
        self.stage
    }
    pub fn charge(&mut self, count: usize, stage: usize) -> Result<(), RdyError> {
        if self.steps.checked_add(count).is_none_or(|n| n > MAX_STEPS) {
            return Err(RdyError::new(
                E_LIMIT,
                format!("query used all of its 4000000 steps at stage {stage}"),
                FIX,
            ));
        }
        self.steps += count;
        Ok(())
    }
    pub fn rows(&self, count: usize, stage: usize) -> Result<(), RdyError> {
        if count > MAX_ROWS {
            return Err(RdyError::new(
                E_LIMIT,
                format!("query holds more than 250000 rows after stage {stage}"),
                FIX,
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub name: String,
    pub id: BlockId,
    pub depth: u8,
    pub via: Vec<BlockId>,
}

/// An immutable JSON value shared between rows until a reply is serialized.
#[derive(Clone, Debug)]
pub struct QueryValue(Arc<Value>);
impl QueryValue {
    fn owned(value: Value) -> Self {
        Self(Arc::new(value))
    }
}
impl Deref for QueryValue {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.0
    }
}
impl PartialEq<Value> for QueryValue {
    fn eq(&self, other: &Value) -> bool {
        **self == *other
    }
}
impl Serialize for QueryValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_ref().serialize(serializer)
    }
}

#[derive(Default)]
struct ValueCache(HashMap<(BlockId, String), QueryValue>);
impl ValueCache {
    /// The computed `summary` column. Its key is no `Field` debug text, so it never shares a
    /// cache entry with an authored `fields.summary`.
    fn summary(&mut self, ctx: &FilterContext<'_>, binding: &Binding) -> QueryValue {
        let key = (binding.id.clone(), "computed summary".to_string());
        self.0
            .entry(key)
            .or_insert_with(|| {
                QueryValue::owned(
                    ctx.materialized()
                        .get(&binding.id)
                        .map_or(Value::Null, |block| json!(compact_summary(block))),
                )
            })
            .clone()
    }
    fn get(&mut self, ctx: &FilterContext<'_>, binding: &Binding, field: &Field) -> QueryValue {
        let key = (binding.id.clone(), format!("{field:?}"));
        self.0
            .entry(key)
            .or_insert_with(|| {
                QueryValue::owned(
                    ctx.materialized()
                        .get(&binding.id)
                        .map_or(Value::Null, |block| ctx.query_value(field, block)),
                )
            })
            .clone()
    }
}

#[derive(Clone, Debug)]
pub struct QueryRow {
    pub bindings: Vec<Binding>,
    pub values: Vec<QueryValue>,
    /// Count groups preserve contributing identities without copying whole input rows.
    pub contributors: Vec<Vec<Binding>>,
}
impl QueryRow {
    fn current(&self) -> &BlockId {
        &self.bindings.last().expect("block row").id
    }
}

#[derive(Clone, Debug)]
pub struct RowResult {
    pub columns: Vec<String>,
    pub rows: Vec<QueryRow>,
    pub steps: usize,
}

/// A single scoped, ordered adjacency index for link predicates and follow stages.
pub(crate) struct OrderedAdjacency {
    entries: HashMap<(BlockId, bool, String), Vec<BlockId>>,
}
impl OrderedAdjacency {
    fn needed(expr: &Expr, kinds: &mut Vec<(Dir, LinkKind)>) {
        match expr {
            Expr::Linked {
                dir, kind, inner, ..
            } => {
                let pair = (*dir, kind.clone());
                if !kinds.contains(&pair) {
                    kinds.push(pair);
                }
                if let Some(inner) = inner {
                    Self::needed(inner, kinds);
                }
            }
            Expr::And(parts) | Expr::Or(parts) => {
                for part in parts {
                    Self::needed(part, kinds);
                }
            }
            Expr::Not(inner) => Self::needed(inner, kinds),
            _ => {}
        }
    }

    fn key(id: &BlockId, dir: Dir, kind: &LinkKind) -> (BlockId, bool, String) {
        (id.clone(), dir == Dir::Out, format!("{kind:?}"))
    }

    fn build(
        query: &Query,
        ctx: &FilterContext<'_>,
        ids: &[BlockId],
        order: &BTreeMap<BlockId, usize>,
    ) -> Self {
        let mut kinds = Vec::new();
        Self::needed(&query.filter.expr, &mut kinds);
        for stage in &query.stages {
            match &stage.value {
                Stage::Where(filter) => Self::needed(&filter.expr, &mut kinds),
                Stage::Follow { dir, kind, .. } => {
                    let pair = (*dir, kind.clone());
                    if !kinds.contains(&pair) {
                        kinds.push(pair);
                    }
                }
                _ => {}
            }
        }
        let mut entries = HashMap::new();
        for (dir, kind) in kinds {
            for id in ids {
                let targets = ctx.query_targets(id, dir, &kind, order);
                if !targets.is_empty() {
                    entries.insert(Self::key(id, dir, &kind), targets);
                }
            }
        }
        Self { entries }
    }

    pub(crate) fn targets(&self, id: &BlockId, dir: Dir, kind: &LinkKind) -> &[BlockId] {
        self.entries
            .get(&Self::key(id, dir, kind))
            .map_or(&[], Vec::as_slice)
    }
}

fn value(
    ctx: &FilterContext<'_>,
    row: &QueryRow,
    column: &Column,
    emitted: &[String],
    cache: &mut ValueCache,
) -> QueryValue {
    if !emitted.is_empty() {
        return emitted
            .iter()
            .position(|s| *s == column.label())
            .and_then(|i| row.values.get(i).cloned())
            .unwrap_or_else(|| QueryValue::owned(Value::Null));
    }
    let binding = column
        .binding
        .as_ref()
        .and_then(|name| row.bindings.iter().find(|b| b.name == name.as_str()))
        .or_else(|| row.bindings.last());
    let Some(binding) = binding else {
        return QueryValue::owned(Value::Null);
    };
    match &column.field {
        Field::Custom(name) if column.computed && name == "depth" => {
            QueryValue::owned(json!(binding.depth))
        }
        Field::Custom(name) if column.computed && name == "via" => QueryValue::owned(json!(
            binding.via.iter().map(BlockId::as_str).collect::<Vec<_>>()
        )),
        Field::Custom(name) if column.computed && name == "summary" => cache.summary(ctx, binding),
        _ => cache.get(ctx, binding, &column.field),
    }
}

/// Null sorts last in either direction; numbers are compared without an f64 conversion.
fn compare(a: &Value, b: &Value) -> Ordering {
    if a.is_null() {
        return if b.is_null() {
            Ordering::Equal
        } else {
            Ordering::Greater
        };
    }
    if b.is_null() {
        return Ordering::Less;
    }
    let rank = |v: &Value| match v {
        Value::Bool(_) => 0,
        Value::Number(_) => 1,
        Value::String(_) => 2,
        _ => 3,
    };
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Number(a), Value::Number(b)) => {
            match (
                a.as_i64()
                    .map(i128::from)
                    .or_else(|| a.as_u64().map(i128::from)),
                b.as_i64()
                    .map(i128::from)
                    .or_else(|| b.as_u64().map(i128::from)),
            ) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => a
                    .as_f64()
                    .partial_cmp(&b.as_f64())
                    .unwrap_or(Ordering::Equal),
            }
        }
        (Value::String(a), Value::String(b)) => a.as_bytes().cmp(b.as_bytes()),
        _ => a.to_string().as_bytes().cmp(b.to_string().as_bytes()),
    })
}
fn cmp_tuple(a: &[QueryValue], b: &[QueryValue]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| compare(a, b))
        .find(|o| !o.is_eq())
        .unwrap_or(Ordering::Equal)
}
fn emit(rows: &mut Vec<QueryRow>, row: QueryRow, budget: &mut QueryBudget) -> Result<(), RdyError> {
    budget.rows(rows.len().saturating_add(1), budget.stage)?;
    rows.push(row);
    Ok(())
}

/// One BFS per input row. Charge the full edge degree before looking at unique targets;
/// retain the first parent at each depth in reading order.
pub(crate) fn follow_rows(
    inputs: Vec<QueryRow>,
    stage: &Stage,
    order: &BTreeMap<BlockId, usize>,
    adjacency: &OrderedAdjacency,
    budget: &mut QueryBudget,
) -> Result<Vec<QueryRow>, RdyError> {
    let Stage::Follow {
        dir,
        kind,
        min,
        max,
        name,
    } = stage
    else {
        unreachable!("follow_rows takes a follow stage");
    };
    let mut output = Vec::new();
    for row in inputs {
        let start = row.current().clone();
        let mut visited = BTreeSet::from([start.clone()]);
        let mut frontier = vec![(start, Vec::<BlockId>::new())];
        for depth in 1..=*max {
            let mut next = Vec::new();
            for (id, path) in frontier {
                let targets = adjacency.targets(&id, *dir, kind);
                budget.charge(targets.len(), budget.stage)?;
                for target in targets {
                    if visited.insert(target.clone()) {
                        let mut via = path.clone();
                        if depth > 1 {
                            via.push(id.clone());
                        }
                        next.push((target.clone(), via));
                    }
                }
            }
            next.sort_by_key(|(id, _)| (order.get(id).copied().unwrap_or(usize::MAX), id.clone()));
            if depth >= *min {
                for (id, via) in &next {
                    budget.charge(1, budget.stage)?;
                    let mut added = row.clone();
                    added.bindings.push(Binding {
                        name: name.as_str().into(),
                        id: id.clone(),
                        depth,
                        via: via.clone(),
                    });
                    emit(&mut output, added, budget)?;
                }
            }
            frontier = next;
        }
    }
    Ok(output)
}

fn project_rows(
    mut rows: Vec<QueryRow>,
    columns: &[Spanned<Column>],
    ctx: &FilterContext<'_>,
    budget: &mut QueryBudget,
    cache: &mut ValueCache,
) -> Result<Vec<QueryRow>, RdyError> {
    for row in &mut rows {
        budget.charge(1, budget.stage)?;
        row.values = columns
            .iter()
            .map(|c| value(ctx, row, &c.value, &[], cache))
            .collect();
    }
    Ok(rows)
}

fn count_rows(
    rows: Vec<QueryRow>,
    by: &[Spanned<Column>],
    ctx: &FilterContext<'_>,
    budget: &mut QueryBudget,
    cache: &mut ValueCache,
) -> Result<Vec<QueryRow>, RdyError> {
    let mut groups: Vec<(Vec<QueryValue>, QueryRow, usize)> = Vec::new();
    let mut positions = BTreeMap::<String, usize>::new();
    for row in rows {
        budget.charge(1, budget.stage)?;
        let keys: Vec<QueryValue> = by
            .iter()
            .map(|c| value(ctx, &row, &c.value, &[], cache))
            .collect();
        let serialized = serde_json::to_string(&keys).expect("JSON values serialize");
        if let Some(&position) = positions.get(&serialized) {
            let (_, representative, count) = &mut groups[position];
            *count += 1;
            representative.contributors.push(row.bindings);
        } else {
            budget.rows(groups.len() + 1, budget.stage)?;
            let mut representative = row;
            representative
                .contributors
                .push(representative.bindings.clone());
            positions.insert(serialized, groups.len());
            groups.push((keys, representative, 1));
        }
    }
    if groups.is_empty() && by.is_empty() {
        groups.push((
            Vec::new(),
            QueryRow {
                bindings: Vec::new(),
                values: Vec::new(),
                contributors: Vec::new(),
            },
            0,
        ));
    }
    groups.sort_by(|a, b| cmp_tuple(&a.0, &b.0));
    Ok(groups
        .into_iter()
        .map(|(mut keys, mut row, count)| {
            keys.push(QueryValue::owned(json!(count)));
            row.values = keys;
            row
        })
        .collect())
}

pub fn evaluate_rows(query: &Query, ctx: &FilterContext<'_>) -> Result<RowResult, RdyError> {
    let m = ctx.materialized();
    let reading = reading_order(m);
    let order: BTreeMap<_, _> = reading
        .iter()
        .cloned()
        .enumerate()
        .map(|(n, id)| (id, n))
        .collect();
    let adjacency = OrderedAdjacency::build(query, ctx, &reading, &order);
    let mut memo = HashMap::new();
    let mut budget = QueryBudget { steps: 0, stage: 1 };
    let mut rows = Vec::new();
    for id in reading {
        budget.charge(1, 1)?;
        if ctx.matches_counted(&query.filter, &id, &mut budget, &adjacency, &mut memo)? {
            emit(
                &mut rows,
                QueryRow {
                    bindings: vec![Binding {
                        name: "start".into(),
                        id,
                        depth: 0,
                        via: Vec::new(),
                    }],
                    values: Vec::new(),
                    contributors: Vec::new(),
                },
                &mut budget,
            )?;
        }
    }
    let mut emitted = Vec::<String>::new();
    let mut cache = ValueCache::default();
    for (i, stage) in query.stages.iter().enumerate() {
        budget.stage = i + 2;
        rows = match &stage.value {
            Stage::Where(filter) => {
                let mut kept = Vec::new();
                for row in rows {
                    budget.charge(1, budget.stage)?;
                    if ctx.matches_counted(
                        filter,
                        row.current(),
                        &mut budget,
                        &adjacency,
                        &mut memo,
                    )? {
                        kept.push(row);
                    }
                }
                kept
            }
            Stage::Follow { .. } => {
                follow_rows(rows, &stage.value, &order, &adjacency, &mut budget)?
            }
            Stage::Select(columns) => {
                let projected = project_rows(rows, columns, ctx, &mut budget, &mut cache)?;
                emitted = columns.iter().map(|c| c.value.label()).collect();
                projected
            }
            Stage::Count(columns) => {
                let counted = count_rows(rows, columns, ctx, &mut budget, &mut cache)?;
                emitted = columns
                    .iter()
                    .map(|c| c.value.label())
                    .chain(std::iter::once("count".into()))
                    .collect();
                counted
            }
            Stage::Distinct(columns) => {
                let mut kept: Vec<QueryRow> = Vec::new();
                let mut seen = BTreeSet::new();
                for row in rows {
                    budget.charge(1, budget.stage)?;
                    let keys: Vec<QueryValue> = if columns.is_empty() {
                        if !emitted.is_empty() {
                            row.values.clone()
                        } else {
                            row.bindings
                                .iter()
                                .map(|b| {
                                    QueryValue::owned(json!([
                                        b.id.as_str(),
                                        b.depth,
                                        b.via.iter().map(BlockId::as_str).collect::<Vec<_>>()
                                    ]))
                                })
                                .collect()
                        }
                    } else {
                        columns
                            .iter()
                            .map(|c| value(ctx, &row, &c.value, &emitted, &mut cache))
                            .collect()
                    };
                    if seen.insert(serde_json::to_string(&keys).expect("JSON values serialize")) {
                        kept.push(row);
                    }
                }
                kept
            }
            Stage::Sort(sorts) => {
                let mut decorated = Vec::with_capacity(rows.len());
                for row in rows {
                    budget.charge(1, budget.stage)?;
                    let keys = sorts
                        .iter()
                        .map(|s| value(ctx, &row, &s.column.value, &emitted, &mut cache))
                        .collect::<Vec<_>>();
                    decorated.push((row, keys));
                }
                decorated.sort_by(|a, b| compare_sorts(&a.1, &b.1, sorts));
                decorated.into_iter().map(|(row, _)| row).collect()
            }
            Stage::Limit(n) => {
                budget.charge(rows.len(), budget.stage)?;
                rows.truncate(*n);
                rows
            }
        };
        budget.rows(rows.len(), budget.stage)?;
    }
    if emitted.is_empty() {
        let names = rows
            .first()
            .map(|row| {
                row.bindings
                    .iter()
                    .take(row.bindings.len() - 1)
                    .map(|b| format!("{}.id", b.name))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| {
                let mut bindings = vec!["start".to_string()];
                for stage in &query.stages {
                    if let Stage::Follow { name, .. } = &stage.value {
                        bindings.push(name.as_str().to_string());
                    }
                }
                if bindings.len() > 1 {
                    bindings.pop();
                    bindings.into_iter().map(|b| format!("{b}.id")).collect()
                } else {
                    Vec::new()
                }
            });
        emitted = names
            .into_iter()
            .chain(["id", "type", "path", "summary"].map(str::to_string))
            .collect();
        for row in &mut rows {
            row.values = row
                .bindings
                .iter()
                .take(row.bindings.len() - 1)
                .map(|b| QueryValue::owned(json!(b.id.as_str())))
                .collect();
            let b = row.bindings.last().expect("scope block");
            row.values.extend([
                cache.get(ctx, b, &Field::Id),
                cache.get(ctx, b, &Field::Type),
                cache.get(ctx, b, &Field::Path),
                cache.summary(ctx, b),
            ]);
        }
    }
    Ok(RowResult {
        columns: emitted,
        rows,
        steps: budget.steps,
    })
}
fn compare_sorts(a: &[QueryValue], b: &[QueryValue], sorts: &[SortColumn]) -> Ordering {
    a.iter()
        .zip(b)
        .zip(sorts)
        .map(|((a, b), s)| {
            let order = compare(a, b);
            if s.descending && !a.is_null() && !b.is_null() {
                order.reverse()
            } else {
                order
            }
        })
        .find(|o| !o.is_eq())
        .unwrap_or(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::{QueryValue, compare, compare_sorts};
    use rdy_schema::query::{Column, SortColumn, Spanned};
    use serde_json::json;
    use std::cmp::Ordering;

    #[test]
    fn sorts_json_numbers_numerically_across_signed_unsigned_and_float_ranges() {
        assert_eq!(
            compare(&json!(u64::MAX), &json!(u64::MAX - 1)),
            Ordering::Greater
        );
        assert_eq!(compare(&json!(-1), &json!(u64::MAX)), Ordering::Less);
        assert_eq!(compare(&json!(1.5), &json!(2)), Ordering::Less);
        assert_eq!(compare(&json!(2), &json!(1.5)), Ordering::Greater);
    }
    #[test]
    fn sorts_every_value_kind_and_canonical_json_bytes_without_float_rounding() {
        let ordered = [
            json!(false),
            json!(true),
            json!(i64::MIN),
            json!(i64::MAX),
            json!(u64::MAX),
            json!("A"),
            json!("é"),
            json!([1, 2]),
            json!({"z":1,"a":"\n"}),
            json!(null),
        ];
        for pair in ordered.windows(2) {
            assert_eq!(compare(&pair[0], &pair[1]), Ordering::Less);
        }
        assert_eq!(
            json!({"z":1,"a":"\n"}).to_string(),
            "{\"a\":\"\\n\",\"z\":1}"
        );
        assert_eq!(json!(["\u{0001}"]).to_string(), "[\"\\u0001\"]");
    }
    #[test]
    fn null_is_last_for_both_sort_directions() {
        for descending in [false, true] {
            let sorts = [SortColumn {
                column: Spanned {
                    value: Column::parse("id").unwrap(),
                    span: 0..2,
                },
                descending,
            }];
            assert_eq!(
                compare_sorts(
                    &[QueryValue::owned(json!(null))],
                    &[QueryValue::owned(json!(1))],
                    &sorts
                ),
                Ordering::Greater
            );
            assert_eq!(
                compare_sorts(
                    &[QueryValue::owned(json!(1))],
                    &[QueryValue::owned(json!(null))],
                    &sorts
                ),
                Ordering::Less
            );
            assert_eq!(
                compare_sorts(
                    &[QueryValue::owned(json!(1))],
                    &[QueryValue::owned(json!(1))],
                    &sorts
                ),
                Ordering::Equal
            );
        }
    }
}
