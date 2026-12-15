//! The filter evaluator: what a parsed filter means for one block, over inputs its caller
//! supplies, and `rdy_query`'s read over a scope.
//!
//! `FilterContext` is pure. It resolves no scope and reads no store, so a caller can evaluate a
//! state that is not stored yet. `ReadState::scope_inputs` is the one place that reads a scope's
//! sets for a filter, and the coverage refusals at a past landing or in a proposal version live
//! there, not in the evaluator.
//!
//! Each link test keeps its inner result per block, so one query costs at most
//! (tests in the filter) x (blocks + edges) evaluations. The parser bounds the recursion.
use crate::areas::block_areas;
use crate::as_built::{AsBuilt, Resolver, Status};
use crate::coverage::change::candidate_build;
use crate::coverage::{CoverageIssues, rollup};
use crate::cursor;
use crate::diff::reading_order;
use crate::error::{E_BAD_INPUT, E_LIMIT, E_PAGE_STALE, PAGE_STALE_FIX, RdyError};
use crate::gate::changes_of;
use crate::keys::key_of;
use crate::materialize::Materialized;
use crate::query::{compact_summary, field_json};
use crate::{ReadState, Scope, now_ms};
use rdy_graph::{EdgeKind, Graph};
use rdy_model::{Block, BlockId, FieldValue, Hash};
use rdy_schema::filter::{Dir, Expr, Field, Filter, FilterError, LinkKind, Op, Value, parse};
use rdy_schema::{AreaMatcher, Pack, Trait};
use serde::Serialize;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;

pub const FILTER_FIX: &str = "read the filter guide in rdy_schema, or run rdy q --help";
pub const QUERY_DEFAULT_TOKENS: usize = 4_000;

/// The domain of a query page's token.
const TOKEN_DOMAIN: &[u8] = b"rdy-query-1\0";
/// The tool that a query cursor's refusal names.
const QUERY_TOOL: &str = "rdy_query";

/// `E_BAD_INPUT` with `FilterError`'s text and `FILTER_FIX`.
pub fn filter_error(e: FilterError) -> RdyError {
    RdyError::new(E_BAD_INPUT, e.to_string(), FILTER_FIX)
}

/// What one evaluation reads. The caller supplies every member; an empty set is right for a
/// set that no filter needs (`Filter::needs`).
pub struct FilterInputs<'a> {
    pub pack: &'a Pack,
    pub m: &'a Materialized,
    pub graph: &'a Graph,
    pub areas: &'a AreaMatcher,
    pub suspects: &'a BTreeSet<BlockId>,
    pub tensions: &'a BTreeSet<BlockId>,
    pub coverage: &'a BTreeMap<BlockId, u32>,
}

/// One filter this context has evaluated, and each of its link tests' inner results per block.
/// The results are keyed by the inner expression's address in this copy of the filter, which
/// the context keeps for as long as it keeps the results.
struct Evaluated {
    filter: Filter,
    inner: RefCell<HashMap<usize, HashMap<BlockId, bool>>>,
}

/// The inputs, and each link test's inner results per block.
pub struct FilterContext<'a> {
    inputs: FilterInputs<'a>,
    filters: RefCell<Vec<Rc<Evaluated>>>,
    evaluations: Cell<usize>,
    /// ab2: the as-built status of the supplied state, made when a test first reads it.
    as_built: OnceCell<Resolver<'a>>,
}

impl<'a> FilterContext<'a> {
    /// Pure: no scope resolution and no store read. Never fails.
    pub fn from_parts(inputs: FilterInputs<'a>) -> FilterContext<'a> {
        FilterContext {
            inputs,
            filters: RefCell::new(Vec::new()),
            evaluations: Cell::new(0),
            as_built: OnceCell::new(),
        }
    }

    /// Whether `block` matches; false when `inputs.m` lacks it. The answer depends only on the
    /// inputs.
    pub fn matches(&self, filter: &Filter, block: &BlockId) -> bool {
        let Some(b) = self.inputs.m.get(block) else {
            return false;
        };
        let evaluated = self.evaluated(filter);
        self.eval(&evaluated, &evaluated.filter.expr, b)
    }

    pub fn materialized(&self) -> &Materialized {
        self.inputs.m
    }

    /// Query values keep missing facts as null, without changing legacy filter semantics.
    pub fn query_value(&self, field: &Field, b: &Block) -> serde_json::Value {
        use serde_json::{Value as J, json};
        let m = self.inputs.m;
        match field {
            Field::Id => json!(b.id.as_str()),
            Field::Key => key_of(b).map_or(J::Null, |v| json!(v)),
            Field::Type => json!(b.block_type),
            Field::Trait => {
                let mut traits = self.traits_of(b);
                traits.sort_unstable();
                traits.dedup();
                json!(traits)
            }
            Field::Path => m.path_of(&b.id).map_or(J::Null, |v| json!(v)),
            Field::Doc => m.doc_of(&b.id).map_or(J::Null, |v| json!(v.id.as_str())),
            Field::Area => json!(self.areas_of(b)),
            Field::Lifecycle => self.lifecycle(b).map_or(J::Null, |v| json!(v)),
            Field::Status => status_of(self.inputs.graph, &b.id).map_or(J::Null, |v| json!(v)),
            Field::Suspect => json!(self.inputs.suspects.contains(&b.id)),
            Field::Tension => json!(self.inputs.tensions.contains(&b.id)),
            Field::Coverage => self
                .inputs
                .coverage
                .get(&b.id)
                .map_or(J::Null, |v| json!(v)),
            Field::Planned => planned_of(self.resolver(), &b.id).map_or(J::Null, |v| json!(v)),
            Field::Since => self
                .as_built(b)
                .and_then(|v| v.since)
                .map_or(J::Null, |v| json!(v)),
            // An authored field, even one named `summary`; the computed `summary` column is
            // read by the query rows, never through a field.
            Field::Custom(name) => b.fields.get(name).map_or(J::Null, field_json),
        }
    }

    /// Eligible edge targets in reading order; parallel edges retain multiplicity.
    pub(crate) fn query_targets(
        &self,
        id: &BlockId,
        dir: Dir,
        kind: &LinkKind,
        order: &BTreeMap<BlockId, usize>,
    ) -> Vec<BlockId> {
        let m = self.inputs.m;
        let mut targets: Vec<BlockId> = match (dir, kind) {
            (Dir::Out, LinkKind::Contains) => {
                m.children(Some(id)).iter().map(|b| b.id.clone()).collect()
            }
            (Dir::In, LinkKind::Contains) => m
                .get(id)
                .and_then(|b| b.parent.clone())
                .filter(|id| m.get(id).is_some())
                .into_iter()
                .collect(),
            _ => {
                let edges = if dir == Dir::Out {
                    self.inputs.graph.outgoing(id)
                } else {
                    self.inputs.graph.incoming(id)
                };
                edges
                    .iter()
                    .filter(|edge| match (kind, &edge.kind) {
                        (LinkKind::References, EdgeKind::References) => true,
                        (LinkKind::Link(a), EdgeKind::Link(b)) => a == b,
                        _ => false,
                    })
                    .map(|edge| {
                        if dir == Dir::Out {
                            &edge.to
                        } else {
                            &edge.from
                        }
                    })
                    .filter(|target| m.get(target).is_some())
                    .cloned()
                    .collect()
            }
        };
        targets.sort_by_key(|id| (order.get(id).copied().unwrap_or(usize::MAX), id.clone()));
        targets
    }

    pub(crate) fn matches_counted(
        &self,
        filter: &Filter,
        id: &BlockId,
        budget: &mut crate::query_rows::QueryBudget,
        adjacency: &crate::query_rows::OrderedAdjacency,
        memo: &mut HashMap<(BlockId, String), bool>,
    ) -> Result<bool, RdyError> {
        self.eval_counted(&filter.expr, id, budget, adjacency, memo)
    }

    fn eval_counted(
        &self,
        expr: &Expr,
        id: &BlockId,
        budget: &mut crate::query_rows::QueryBudget,
        adjacency: &crate::query_rows::OrderedAdjacency,
        memo: &mut HashMap<(BlockId, String), bool>,
    ) -> Result<bool, RdyError> {
        let Some(b) = self.inputs.m.get(id) else {
            return Ok(false);
        };
        match expr {
            Expr::And(all) => {
                for e in all {
                    if !self.eval_counted(e, id, budget, adjacency, memo)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Expr::Or(all) => {
                for e in all {
                    if self.eval_counted(e, id, budget, adjacency, memo)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Expr::Not(e) => Ok(!self.eval_counted(e, id, budget, adjacency, memo)?),
            Expr::Compare { field, op, value } => Ok(self.compare(field, *op, value, b)),
            Expr::Has(field) => Ok(self.has(field, b)),
            Expr::Linked {
                dir,
                kind,
                inner,
                none,
            } => {
                let key = (id.clone(), format!("{expr:?}"));
                if let Some(answer) = memo.get(&key) {
                    return Ok(*answer);
                }
                let targets = adjacency.targets(id, *dir, kind);
                budget.charge(targets.len(), budget.stage())?;
                let mut found = false;
                for target in targets {
                    if match inner {
                        Some(e) => self.eval_counted(e, target, budget, adjacency, memo)?,
                        None => true,
                    } {
                        found = true;
                        break;
                    }
                }
                let answer = found != *none;
                memo.insert(key, answer);
                Ok(answer)
            }
        }
    }

    /// Test hook: tests evaluated so far. A link test counts once, and once more for each edge
    /// or child it looks at.
    #[doc(hidden)]
    pub fn evaluations(&self) -> usize {
        self.evaluations.get()
    }

    fn evaluated(&self, filter: &Filter) -> Rc<Evaluated> {
        let mut filters = self.filters.borrow_mut();
        if let Some(found) = filters.iter().find(|e| e.filter == *filter) {
            return Rc::clone(found);
        }
        let added = Rc::new(Evaluated {
            filter: filter.clone(),
            inner: RefCell::new(HashMap::new()),
        });
        filters.push(Rc::clone(&added));
        added
    }

    fn count(&self) {
        self.evaluations
            .set(self.evaluations.get().saturating_add(1));
    }

    fn eval(&self, at: &Evaluated, expr: &Expr, b: &Block) -> bool {
        match expr {
            Expr::Or(all) => all.iter().any(|e| self.eval(at, e, b)),
            Expr::And(all) => all.iter().all(|e| self.eval(at, e, b)),
            Expr::Not(inner) => !self.eval(at, inner, b),
            Expr::Compare { field, op, value } => {
                self.count();
                self.compare(field, *op, value, b)
            }
            Expr::Has(field) => {
                self.count();
                self.has(field, b)
            }
            Expr::Linked {
                dir,
                kind,
                inner,
                none,
            } => {
                self.count();
                self.linked(at, *dir, kind, inner.as_deref(), b) != *none
            }
        }
    }

    /// Whether a block one hop from `b` exists, and matches `inner` when one is given. Only
    /// blocks the supplied materialization holds count.
    fn linked(
        &self,
        at: &Evaluated,
        dir: Dir,
        kind: &LinkKind,
        inner: Option<&Expr>,
        b: &Block,
    ) -> bool {
        let m = self.inputs.m;
        let holds = |other: &BlockId| {
            m.get(other)
                .is_some_and(|o| inner.is_none_or(|e| self.inner_result(at, e, o)))
        };
        let of_kind = |edge: &EdgeKind| {
            self.count();
            match (kind, edge) {
                (LinkKind::References, EdgeKind::References) => true,
                (LinkKind::Link(want), EdgeKind::Link(have)) => want == have,
                _ => false,
            }
        };
        match (kind, dir) {
            (LinkKind::Contains, Dir::Out) => m.children(Some(&b.id)).iter().any(|c| {
                self.count();
                holds(&c.id)
            }),
            (LinkKind::Contains, Dir::In) => b.parent.as_ref().is_some_and(|p| {
                self.count();
                holds(p)
            }),
            (_, Dir::Out) => self
                .inputs
                .graph
                .outgoing(&b.id)
                .iter()
                .filter(|e| of_kind(&e.kind))
                .any(|e| holds(&e.to)),
            (_, Dir::In) => self
                .inputs
                .graph
                .incoming(&b.id)
                .iter()
                .filter(|e| of_kind(&e.kind))
                .any(|e| holds(&e.from)),
        }
    }

    /// `expr`, the inner expression of a link test, at `b`: evaluated once per block.
    fn inner_result(&self, at: &Evaluated, expr: &Expr, b: &Block) -> bool {
        let key = std::ptr::from_ref(expr) as usize;
        if let Some(&known) = at.inner.borrow().get(&key).and_then(|r| r.get(&b.id)) {
            return known;
        }
        let result = self.eval(at, expr, b);
        at.inner
            .borrow_mut()
            .entry(key)
            .or_default()
            .insert(b.id.clone(), result);
        result
    }

    fn lifecycle<'b>(&'b self, b: &'b Block) -> Option<&'b str> {
        lifecycle_of(self.inputs.m, b)
    }

    fn resolver(&self) -> &Resolver<'a> {
        self.as_built
            .get_or_init(|| Resolver::new(self.inputs.pack, self.inputs.m))
    }

    /// `b`'s as-built status in the supplied state; `None` for a block that is no content block.
    fn as_built(&self, b: &Block) -> Option<AsBuilt> {
        self.resolver().status(&b.id)
    }

    fn areas_of(&self, b: &Block) -> Vec<String> {
        areas_of(self.inputs.areas, self.inputs.m, b)
    }

    fn compare(&self, field: &Field, op: Op, value: &Value, b: &Block) -> bool {
        let m = self.inputs.m;
        let text = value_text(value);
        match field {
            Field::Id => text_holds(b.id.as_str(), op, text),
            Field::Key => key_of(b).is_some_and(|k| folded_holds(k, op, text)),
            Field::Type => equality_holds(b.block_type == text, op),
            Field::Trait => any_of_holds(self.traits_of(b), op, text),
            Field::Path => m.path_of(&b.id).is_some_and(|p| text_holds(&p, op, text)),
            Field::Doc => m.doc_of(&b.id).is_some_and(|d| {
                let same = d.id.as_str() == text
                    || key_of(d).is_some_and(|k| k.eq_ignore_ascii_case(text))
                    || m.path_of(&d.id).as_deref() == Some(text);
                equality_holds(same, op)
            }),
            Field::Area => any_of_holds(
                self.areas_of(b).iter().map(String::as_str).collect(),
                op,
                text,
            ),
            Field::Lifecycle => self
                .lifecycle(b)
                .is_some_and(|l| equality_holds(l == text, op)),
            Field::Status => {
                status_of(self.inputs.graph, &b.id).is_some_and(|s| equality_holds(s == text, op))
            }
            Field::Suspect => bool_holds(self.inputs.suspects.contains(&b.id), op, value),
            Field::Tension => bool_holds(self.inputs.tensions.contains(&b.id), op, value),
            Field::Coverage => self
                .inputs
                .coverage
                .get(&b.id)
                .is_some_and(|score| int_holds(i64::from(*score), op, value)),
            Field::Planned => {
                planned_of(self.resolver(), &b.id).is_some_and(|p| bool_holds(p, op, value))
            }
            Field::Since => self
                .as_built(b)
                .and_then(|s| s.since)
                .is_some_and(|have| version_holds(&have, op, text)),
            Field::Custom(name) => b
                .fields
                .get(name)
                .is_some_and(|field| custom_holds(field, op, value)),
        }
    }

    fn has(&self, field: &Field, b: &Block) -> bool {
        let m = self.inputs.m;
        match field {
            Field::Key => key_of(b).is_some(),
            Field::Path => m.path_of(&b.id).is_some(),
            Field::Doc => m.doc_of(&b.id).is_some(),
            Field::Area => !self.areas_of(b).is_empty(),
            Field::Lifecycle => self.lifecycle(b).is_some(),
            Field::Status => status_of(self.inputs.graph, &b.id).is_some(),
            Field::Coverage => self.inputs.coverage.contains_key(&b.id),
            Field::Since => self.as_built(b).is_some_and(|s| s.since.is_some()),
            Field::Custom(name) => b.fields.get(name).is_some_and(|v| *v != FieldValue::Null),
            // the parser refuses `has` of any other field
            Field::Id
            | Field::Type
            | Field::Trait
            | Field::Suspect
            | Field::Tension
            | Field::Planned => false,
        }
    }

    fn traits_of(&self, b: &Block) -> Vec<&'static str> {
        traits_of(self.inputs.pack, b)
    }
}

// The derived values of one block. The filter evaluator and a module rule's input both read them
// here, so a module and a filter rule never disagree on a block (D-ZR2VZ).

/// `b`'s own `lifecycle` field or its nearest ancestor's, as search reads it.
pub(crate) fn lifecycle_of<'b>(m: &'b Materialized, b: &'b Block) -> Option<&'b str> {
    let mut cur = b;
    for _ in 0..=m.len() {
        if let Some(FieldValue::Str(l)) = cur.fields.get("lifecycle") {
            return Some(l);
        }
        cur = m.get(cur.parent.as_ref()?)?;
    }
    None
}

/// The areas `b` is in: ascending and distinct; empty for a pack without areas.
pub(crate) fn areas_of(areas: &AreaMatcher, m: &Materialized, b: &Block) -> Vec<String> {
    if areas.is_empty() {
        return Vec::new();
    }
    block_areas(areas, m, b)
}

/// The traits of `b`'s type in `pack`, in the type's order; empty for a type the pack lacks.
pub(crate) fn traits_of(pack: &Pack, b: &Block) -> Vec<&'static str> {
    pack.block_types
        .get(&b.block_type)
        .map_or_else(Vec::new, |t| {
            t.traits.iter().map(|held| trait_name(*held)).collect()
        })
}

/// The derived status tag of block `id`; `None` for a block that is no decision with a status.
pub(crate) fn status_of(graph: &Graph, id: &BlockId) -> Option<&'static str> {
    graph.status(id).map(|s| s.tag())
}

/// Whether block `id`'s as-built status is planned; `None` for a block that is no content block.
pub(crate) fn planned_of(resolver: &Resolver, id: &BlockId) -> Option<bool> {
    resolver.status(id).map(|s| s.status == Status::Planned)
}

/// The text of a filter value, as written in the filter.
fn value_text(value: &Value) -> &str {
    match value {
        Value::Str(text) | Value::Int { text, .. } | Value::Bool { text, .. } => text,
    }
}

fn equality_holds(same: bool, op: Op) -> bool {
    match op {
        Op::Eq => same,
        Op::Ne => !same,
        _ => false,
    }
}

fn text_holds(have: &str, op: Op, want: &str) -> bool {
    match op {
        Op::StartsWith => have.starts_with(want),
        _ => equality_holds(have == want, op),
    }
}

/// `text_holds` in any ASCII case.
fn folded_holds(have: &str, op: Op, want: &str) -> bool {
    match op {
        Op::StartsWith => have
            .as_bytes()
            .get(..want.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(want.as_bytes())),
        _ => equality_holds(have.eq_ignore_ascii_case(want), op),
    }
}

/// A member of many values: `=` when one equals `want`, `!=` when the member exists and none
/// does.
fn any_of_holds(have: Vec<&str>, op: Op, want: &str) -> bool {
    !have.is_empty() && equality_holds(have.contains(&want), op)
}

fn bool_holds(have: bool, op: Op, want: &Value) -> bool {
    matches!(want, Value::Bool { value, .. } if equality_holds(have == *value, op))
}

/// A since version against a filter's version, in release order; false when either is no
/// version (the parser refuses a filter version that is none).
fn version_holds(have: &str, op: Op, want: &str) -> bool {
    let Some(order) = rdy_schema::as_built::compare(have, want) else {
        return false;
    };
    match op {
        Op::Eq => order.is_eq(),
        Op::Ne => order.is_ne(),
        Op::Lt => order.is_lt(),
        Op::Le => order.is_le(),
        Op::Gt => order.is_gt(),
        Op::Ge => order.is_ge(),
        Op::StartsWith => false,
    }
}

fn int_holds(have: i64, op: Op, want: &Value) -> bool {
    let Value::Int { value, .. } = want else {
        return false;
    };
    match op {
        Op::Eq => have == *value,
        Op::Ne => have != *value,
        Op::Lt => have < *value,
        Op::Le => have <= *value,
        Op::Gt => have > *value,
        Op::Ge => have >= *value,
        Op::StartsWith => false,
    }
}

/// A string, number or boolean field value against a filter value of its own kind. A value of
/// another kind holds for no test.
fn scalar_holds(have: &FieldValue, op: Op, want: &Value) -> bool {
    match (have, want) {
        (FieldValue::Str(have), Value::Str(want)) => text_holds(have, op, want),
        (FieldValue::Int(have), Value::Int { .. }) => int_holds(*have, op, want),
        (FieldValue::Bool(have), Value::Bool { .. }) => bool_holds(*have, op, want),
        _ => false,
    }
}

fn custom_holds(have: &FieldValue, op: Op, want: &Value) -> bool {
    match have {
        FieldValue::List(items) => match op {
            Op::Eq | Op::StartsWith => items.iter().any(|i| scalar_holds(i, op, want)),
            Op::Ne => !items.iter().any(|i| scalar_holds(i, Op::Eq, want)),
            _ => false,
        },
        scalar => scalar_holds(scalar, op, want),
    }
}

fn trait_name(held: Trait) -> &'static str {
    match held {
        Trait::Normative => "normative",
        Trait::Informative => "informative",
        Trait::Defines => "defines",
        Trait::Describes => "describes",
        Trait::Asset => "asset",
        Trait::Structural => "structural",
        Trait::Presentational => "presentational",
    }
}

/// Each scored block's coverage score, `rollup(pack, entry).score`, as a search hit scores it.
pub fn coverage_scores(pack: &Pack, issues: &CoverageIssues) -> BTreeMap<BlockId, u32> {
    issues
        .blocks
        .iter()
        .map(|(id, entry)| (id.clone(), rollup(pack, std::iter::once(entry)).score))
        .collect()
}

/// The query adapter's owned inputs for one scope: the scope's materialization and graph, and
/// only the sets that its filters need.
pub(crate) struct ScopeInputs {
    m: Arc<Materialized>,
    graph: Arc<Graph>,
    suspects: BTreeSet<BlockId>,
    tensions: BTreeSet<BlockId>,
    coverage: BTreeMap<BlockId, u32>,
}

impl ScopeInputs {
    pub(crate) fn inputs<'a>(&'a self, st: &'a ReadState) -> FilterInputs<'a> {
        FilterInputs {
            pack: st.pack(),
            m: &self.m,
            graph: &self.graph,
            areas: st.area_matcher(),
            suspects: &self.suspects,
            tensions: &self.tensions,
            coverage: &self.coverage,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueryMatch {
    pub id: String,
    pub block_type: String,
    pub path: Option<String>,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueryReply {
    pub matches: Vec<QueryMatch>,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

fn query_match(m: &Materialized, id: &BlockId) -> Option<QueryMatch> {
    let b = m.get(id)?;
    Some(QueryMatch {
        id: id.to_string(),
        block_type: b.block_type.clone(),
        path: m.path_of(id),
        summary: compact_summary(b),
    })
}

fn json_len(value: &impl Serialize) -> usize {
    serde_json::to_string(value).map_or(0, |s| s.len())
}

fn query_token(filter: &str, scope_text: &str, ids: &[BlockId]) -> Hash {
    let mut token = TOKEN_DOMAIN.to_vec();
    token.extend_from_slice(filter.as_bytes());
    token.push(0);
    token.extend_from_slice(scope_text.as_bytes());
    token.push(0);
    for id in ids {
        token.extend_from_slice(id.as_str().as_bytes());
        token.push(0);
    }
    Hash::of(&token)
}

/// A cursor whose offset is at or past the matches reads as one that does not parse.
pub(crate) fn bad_page(tool: &str) -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        format!("page is not a cursor from {tool}'s next"),
        "pass next from the previous page, unchanged",
    )
}

/// The matches of `filter` in `scope`: the scope's materialization, and the ids in reading order.
fn matching_ids(
    st: &ReadState,
    scope: &Scope,
    filter: &Filter,
) -> Result<(Arc<Materialized>, Vec<BlockId>), RdyError> {
    let inputs = st.scope_inputs(scope, &[filter])?;
    let m = Arc::clone(&inputs.m);
    let ctx = FilterContext::from_parts(inputs.inputs(st));
    let ids = reading_order(&m)
        .into_iter()
        .filter(|id| ctx.matches(filter, id))
        .collect();
    Ok((m, ids))
}

impl ReadState {
    /// Capture all inputs required by filters and columns before evaluating any row stage.
    pub fn evaluate_query_rows(
        &self,
        scope: &Scope,
        query: &rdy_schema::query::Query,
    ) -> Result<crate::query_rows::RowResult, RdyError> {
        let needs = query.needs();
        let inputs =
            self.scope_inputs_needed(scope, needs.suspect, needs.tension, needs.coverage)?;
        let ctx = FilterContext::from_parts(inputs.inputs(self));
        crate::query_rows::evaluate_rows(query, &ctx)
    }

    /// The inputs of `filters` in `scope`. A filter that needs coverage at a past landing or in
    /// a proposal version is refused here, with `coverage_scope`'s refusal.
    pub(crate) fn scope_inputs(
        &self,
        scope: &Scope,
        filters: &[&Filter],
    ) -> Result<ScopeInputs, RdyError> {
        let needs = filters.iter().map(|f| f.needs());
        let (mut suspect, mut tension, mut coverage) = (false, false, false);
        for n in needs {
            suspect |= n.suspect;
            tension |= n.tension;
            coverage |= n.coverage;
        }
        self.scope_inputs_needed(scope, suspect, tension, coverage)
    }

    fn scope_inputs_needed(
        &self,
        scope: &Scope,
        suspect: bool,
        tension: bool,
        coverage: bool,
    ) -> Result<ScopeInputs, RdyError> {
        if coverage {
            self.coverage_scope(scope)?;
        }
        Ok(ScopeInputs {
            m: self.materialized(scope)?,
            graph: self.graph(scope)?,
            suspects: if suspect {
                self.suspects(scope)?.into_iter().map(|s| s.block).collect()
            } else {
                BTreeSet::new()
            },
            tensions: if tension {
                self.open_tension_blocks(now_ms())?
            } else {
                BTreeSet::new()
            },
            coverage: if coverage {
                coverage_scores(self.pack(), &*self.coverage_issues(scope)?)
            } else {
                BTreeMap::new()
            },
        })
    }

    /// Every match in reading order, with no cut: what `rdy q` prints.
    pub fn query(&self, scope: &Scope, filter: &str) -> Result<QueryReply, RdyError> {
        let parsed = parse(filter, self.pack()).map_err(filter_error)?;
        let (m, ids) = matching_ids(self, scope, &parsed)?;
        Ok(QueryReply {
            total: ids.len(),
            matches: ids.iter().filter_map(|id| query_match(&m, id)).collect(),
            next: None,
        })
    }

    /// The page that fits `max_tokens`; cursors name `rdy_query`. A page fits when its JSON
    /// length in bytes, divided by 4 and rounded down, is at most `max_tokens`.
    pub fn query_page(
        &self,
        scope: &Scope,
        scope_text: &str,
        filter: &str,
        page: Option<&str>,
        max_tokens: usize,
    ) -> Result<QueryReply, RdyError> {
        let parsed = parse(filter, self.pack()).map_err(filter_error)?;
        let cursor = page.map(|p| cursor::parse(p, QUERY_TOOL)).transpose()?;
        let (m, ids) = matching_ids(self, scope, &parsed)?;
        let total = ids.len();
        let token = query_token(filter, scope_text, &ids);
        let start = match cursor {
            None => 0,
            Some((t, _)) if t != token => {
                return Err(RdyError::new(
                    E_PAGE_STALE,
                    "the matches behind this page changed since the first page, or the query differs",
                    PAGE_STALE_FIX,
                ));
            }
            Some((_, offset)) if offset >= total => return Err(bad_page(QUERY_TOOL)),
            Some((_, offset)) => offset,
        };

        let fits = |bytes: usize| bytes / 4 <= max_tokens;
        let fixed = json_len(&QueryReply {
            matches: vec![],
            total,
            next: None,
        });
        let fixed_with_next = json_len(&QueryReply {
            matches: vec![],
            total,
            next: Some(cursor::make(&token, total)),
        });

        // Each match is counted once. A run that does not fit without `next` cannot fit with it,
        // so the walk stops there.
        let mut matches = vec![];
        let mut bytes = 0usize;
        let mut fit_with_next = 0;
        let mut whole = fits(fixed);
        for id in &ids[start..] {
            let Some(row) = query_match(&m, id) else {
                continue;
            };
            let comma = usize::from(!matches.is_empty());
            let joined = bytes.saturating_add(json_len(&row)).saturating_add(comma);
            if !fits(fixed.saturating_add(joined)) {
                whole = false;
                break;
            }
            if fits(fixed_with_next.saturating_add(joined)) {
                fit_with_next = matches.len() + 1;
            }
            matches.push(row);
            bytes = joined;
        }
        if whole {
            return Ok(QueryReply {
                matches,
                total,
                next: None,
            });
        }
        if !fits(fixed_with_next) {
            return Err(RdyError::new(
                E_LIMIT,
                "the token budget cannot hold the reply metadata",
                "increase max_tokens",
            ));
        }
        if fit_with_next == 0 {
            return Err(RdyError::new(
                E_LIMIT,
                "the token budget cannot hold one match",
                "increase max_tokens",
            ));
        }
        matches.truncate(fit_with_next);
        Ok(QueryReply {
            matches,
            total,
            next: Some(cursor::make(&token, start + fit_with_next)),
        })
    }
}

/// Tests only: the prospective canon of `changes` on canon, as the queue builds a candidate's.
#[doc(hidden)]
pub fn candidate_for_tests(
    st: &ReadState,
    changes: &[Hash],
) -> Result<(Arc<Materialized>, Arc<Graph>), RdyError> {
    let changes = changes_of(st, changes)?;
    let built = candidate_build(st, &changes)?;
    let graph = Arc::clone(built.graph.get_or_init(|| {
        Arc::new(Graph::build_with(
            built.m.iter(),
            Arc::clone(st.reader().tracking()),
        ))
    }));
    Ok((Arc::clone(&built.m), graph))
}
