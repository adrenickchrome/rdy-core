//! Synthetic projects for benchmarks and performance tests.
use crate::{Rdy, Session, WriteRequest};
use rdy_model::{BlockId, Role};
use serde_json::json;
use std::path::Path;

pub fn generate(project: &Path, blocks: usize) -> Vec<BlockId> {
    let mut r = Rdy::init(project, "rdy-standard").expect("init");
    let s = Session {
        actor: "agent:bench".into(),
        run: None,
        role: Role::Writer,
        kind: crate::SessionKind::Human,
    };
    let mut ids = vec![];
    let mut doc_no = 0;
    while ids.len() < blocks {
        let mut ops: Vec<serde_json::Value> = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "fields": {"title": format!("Doc {doc_no}"), "doc_type": "constraints"}}),
        ];
        for sec in 0..10 {
            ops.push(json!({"op": "create", "type": "section", "id": format!("$s{sec}"), "parent": "$d", "fields": {"title": if sec == 0 { "Constraints".to_string() } else { format!("Part {sec}") }}}));
        }
        let res = r
            .write(
                &s,
                WriteRequest {
                    view: "work".into(),
                    ops: serde_json::from_value(json!(ops)).unwrap(),
                    justification: None,
                    message: String::new(),
                },
            )
            .expect("doc");
        for sec in 0..10 {
            let parent = res.created[&format!("$s{sec}")].clone();
            let mut prev: Option<String> = None;
            let mut batch: Vec<serde_json::Value> = vec![];
            for i in 0..100 {
                if ids.len() + batch.len() >= blocks {
                    break;
                }
                let body = match (&prev, i % 10) {
                    (Some(p), 0) => format!("Claim {i} builds on {{{{{p}}}}}."),
                    _ => format!("Claim {i} in doc {doc_no} section {sec}."),
                };
                batch.push(json!({"op": "create", "type": "claim", "id": format!("$c{i}"), "parent": parent, "body": body}));
                if i % 10 == 9 {
                    let r2 = r
                        .write(
                            &s,
                            WriteRequest {
                                view: "work".into(),
                                ops: serde_json::from_value(json!(batch)).unwrap(),
                                justification: None,
                                message: String::new(),
                            },
                        )
                        .expect("claims");
                    let mut created: Vec<(usize, String)> = r2
                        .created
                        .iter()
                        .map(|(k, v)| (k.trim_start_matches("$c").parse().unwrap(), v.clone()))
                        .collect();
                    created.sort();
                    prev = created.last().map(|(_, v)| v.clone());
                    ids.extend(
                        created
                            .into_iter()
                            .map(|(_, v)| BlockId::parse(&v).unwrap()),
                    );
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                let r2 = r
                    .write(
                        &s,
                        WriteRequest {
                            view: "work".into(),
                            ops: serde_json::from_value(json!(batch)).unwrap(),
                            justification: None,
                            message: String::new(),
                        },
                    )
                    .expect("claims");
                ids.extend(r2.created.values().map(|v| BlockId::parse(v).unwrap()));
            }
            if ids.len() >= blocks {
                break;
            }
        }
        doc_no += 1;
    }
    ids
}

/// A tree-shaped synthetic project: `folders` folders (10 top level, the rest under them), each
/// with `docs_per_folder` docs of one section holding `claims_per_doc` claims. Returns doc paths.
pub fn generate_tree(
    project: &Path,
    folders: usize,
    docs_per_folder: usize,
    claims_per_doc: usize,
) -> Vec<String> {
    let mut r = Rdy::init(project, "rdy-standard").expect("init");
    let s = Session {
        actor: "agent:bench".into(),
        run: None,
        role: Role::Writer,
        kind: crate::SessionKind::Human,
    };
    let w = |r: &mut Rdy, ops: Vec<serde_json::Value>| {
        r.write(
            &s,
            WriteRequest {
                view: "work".into(),
                ops: serde_json::from_value(json!(ops)).unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .expect("write")
    };
    let top = folders.min(10);
    let mut folder_paths: Vec<(String, String)> = vec![];
    let res = w(
        &mut r,
        (0..top)
            .map(|i| json!({"op": "create", "type": "folder", "id": format!("$f{i}"), "fields": {"name": format!("area-{i}")}}))
            .collect(),
    );
    for i in 0..top {
        folder_paths.push((res.created[&format!("$f{i}")].clone(), format!("area-{i}")));
    }
    for i in top..folders {
        let (pid, ppath) = folder_paths[i % top].clone();
        let res = w(
            &mut r,
            vec![
                json!({"op": "create", "type": "folder", "parent": pid, "fields": {"name": format!("part-{i}")}}),
            ],
        );
        folder_paths.push((res.created["op0"].clone(), format!("{ppath}/part-{i}")));
    }
    let mut docs = vec![];
    for (fid, fpath) in &folder_paths {
        for d in 0..docs_per_folder {
            let mut ops = vec![
                json!({"op": "create", "type": "doc", "id": "$d", "parent": fid, "fields": {"name": format!("doc-{d}"), "title": format!("Doc {d}"), "doc_type": "constraints"}}),
                json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Constraints"}}),
            ];
            for c in 0..claims_per_doc {
                ops.push(json!({"op": "create", "type": "claim", "parent": "$s", "body": format!("Claim {c} of doc {d}.")}));
            }
            w(&mut r, ops);
            docs.push(format!("{fpath}/doc-{d}"));
        }
    }
    docs
}

/// The default shape of [`generate_dense`], like a decision-heavy design corpus: about 5,000
/// blocks, about 32,000 links, and about 85 decisions that reach each requirement or prose block
/// only through the entities it describes.
pub const DENSE_DOCS: usize = 53;
/// The requirement and prose blocks of each doc of the default dense shape.
pub const DENSE_BLOCKS_PER_DOC: usize = 55;
/// The entities of the default dense shape.
pub const DENSE_ENTITIES: usize = 600;
/// The accepted decisions that affect each entity of the default dense shape.
pub const DENSE_DECISIONS_PER_ENTITY: usize = 43;

/// The entities each decision of [`generate_dense`] affects (fewer when the project has fewer).
const DENSE_AFFECTS: usize = 18;
/// Where [`generate_dense`] pins its clock: 5 October 2026, 09:00 UTC.
const DENSE_CLOCK_MS: i64 = 1_791_190_800_000;
/// The seed of [`generate_dense`]'s block ids.
const DENSE_ID_SEED: u64 = 0x4445_4e53_4546_5831;

/// A synthetic project in which blocks and decisions meet at entities, landed in canon.
///
/// Each of the `docs` docs holds `blocks_per_doc` blocks (four requirements to each prose
/// block), and its share of the `entities` entities and of the decisions. Each requirement and
/// prose block `describes` one, two or three entities, in turn. Each entity is affected by
/// `decisions_per_entity` accepted decisions, and each decision affects up to
/// [`DENSE_AFFECTS`] entities. Returns the doc paths.
///
/// The same arguments give the same log on every run: the work runs on a thread of its own with
/// a pinned clock and seeded block ids, so the caller's clock and ids stay as they were.
pub fn generate_dense(
    project: &Path,
    docs: usize,
    blocks_per_doc: usize,
    entities: usize,
    decisions_per_entity: usize,
) -> Vec<String> {
    assert!(docs > 0 && entities > 0, "a doc and an entity at least");
    std::thread::scope(|scope| {
        let built = scope.spawn(|| {
            let _clock = crate::pin_clock(DENSE_CLOCK_MS);
            rdy_model::seed_ids_for_tests(DENSE_ID_SEED);
            dense_project(
                project,
                docs,
                blocks_per_doc,
                entities,
                decisions_per_entity,
            )
        });
        built
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

fn dense_project(
    project: &Path,
    docs: usize,
    blocks_per_doc: usize,
    entities: usize,
    decisions_per_entity: usize,
) -> Vec<String> {
    let mut r = Rdy::init(project, "rdy-standard").expect("init");
    // the approver, since only a session that can land writes an accepted decision
    let s = Session::human("human:bench".into(), Role::Approver).expect("session");
    let w = |r: &mut Rdy, ops: Vec<serde_json::Value>| {
        r.write(
            &s,
            WriteRequest {
                view: "work".into(),
                ops: serde_json::from_value(json!(ops)).unwrap(),
                justification: None,
                message: String::new(),
            },
        )
        .expect("write")
    };
    // item `i` of a kind that is dealt out over the docs in turn belongs to doc `i % docs`
    let dealt = |d: usize, count: usize| (d..count).step_by(docs);

    // the docs, their sections and the entities
    let mut paths = vec![];
    let mut sections: Vec<[String; 2]> = vec![];
    let mut entity_ids = vec![String::new(); entities];
    for d in 0..docs {
        let name = format!("area-{d}");
        let mut ops = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": name, "title": format!("Area {d}"), "doc_type": "page"}}),
            json!({"op": "create", "type": "section", "id": "$terms", "parent": "$d", "fields": {"title": "Entities"}}),
            json!({"op": "create", "type": "section", "id": "$rules", "parent": "$d", "fields": {"title": "Rules"}}),
            json!({"op": "create", "type": "section", "id": "$log", "parent": "$d", "fields": {"title": "Decisions"}}),
        ];
        for e in dealt(d, entities) {
            ops.push(json!({"op": "create", "type": "entity", "id": format!("$e{e}"), "parent": "$terms", "fields": {"name": format!("Entity {e}")}}));
        }
        let res = w(&mut r, ops);
        for e in dealt(d, entities) {
            entity_ids[e] = res.created[&format!("$e{e}")].clone();
        }
        sections.push([res.created["$rules"].clone(), res.created["$log"].clone()]);
        paths.push(name);
    }

    // the requirement and prose blocks, each describing entities spread a third apart, so the
    // decisions of one block's entities do not overlap
    let apart = (entities / 3).max(1);
    for (d, [rules, _]) in sections.iter().enumerate() {
        let ops = (0..blocks_per_doc)
            .map(|c| {
                let n = d * blocks_per_doc + c;
                let first = n * 7 % entities;
                let described: Vec<_> = (0..(1 + n % 3).min(entities))
                    .map(|i| json!({"target": entity_ids[(first + i * apart) % entities]}))
                    .collect();
                let block_type = if n % 5 == 4 { "prose" } else { "requirement" };
                json!({"op": "create", "type": block_type, "parent": rules,
                    "body": format!("Rule {c} of area {d} keeps entity {first} current."),
                    "links": {"describes": described}})
            })
            .collect();
        w(&mut r, ops);
    }

    // the accepted decisions: the affects slots run over the entities in turn, so each entity
    // gets exactly `decisions_per_entity` and no decision names one twice
    let slots = entities * decisions_per_entity;
    let affects = DENSE_AFFECTS.min(entities);
    let decisions = slots.div_ceil(affects);
    for (d, [_, log]) in sections.iter().enumerate() {
        let ops: Vec<_> = dealt(d, decisions)
            .map(|j| {
                let targets: Vec<_> = (j * affects..slots.min((j + 1) * affects))
                    .map(|slot| json!({"target": entity_ids[slot % entities]}))
                    .collect();
                let at = format!("2026-{:02}-{:02}T09:00:00Z", 1 + j % 9, 1 + j % 28);
                json!({"op": "create", "type": "decision", "parent": log,
                    "fields": {"statement": format!("Ruling {j} holds for the entities of area {d}"),
                        "status": "accepted", "decided_at": at, "recorded_at": at},
                    "links": {"affects": targets}})
            })
            .collect();
        if !ops.is_empty() {
            w(&mut r, ops);
        }
    }

    let proposal = r
        .propose(&s, "work", "The dense corpus", Some("A synthetic corpus."))
        .expect("propose");
    r.land(&s, &proposal.id).expect("land");
    paths
}

/// Test hook: builds view `view`'s entry on `st`'s canon head with `merged` as its merge (its
/// included changes are `merged.order`), through the one build function, and returns the
/// materialization and the conflicts.
#[doc(hidden)]
pub fn build_view_entry_for_tests(
    st: &crate::ReadState,
    view: &str,
    merged: rdy_store::merge::Merged,
) -> Result<
    (
        std::sync::Arc<crate::Materialized>,
        std::sync::Arc<Vec<rdy_store::Conflict>>,
    ),
    crate::RdyError,
> {
    let entry = crate::read_state::Entry::new(
        Some(view.to_string()),
        st.canon_head,
        None,
        std::sync::Arc::new(merged.order.clone()),
    );
    let built = crate::read_state::build_entry(
        &st.reader,
        &st.pack,
        st.canon_for(&entry).map(|b| &**b),
        st.near_for(&entry).map(|b| &**b),
        &entry,
        Some(merged),
    )?;
    Ok((built.m, built.conflicts))
}

/// Test hook: scope `scope` of `st` built afresh from the store, with no canon build to share
/// blocks with or to carry a graph or lexicon from, and its graph and lexicon built from its own
/// blocks. A scope that `st` derives from canon must equal it. Not for the in-flight scope.
#[doc(hidden)]
pub fn rebuilt_scope_for_tests(
    st: &crate::ReadState,
    scope: &crate::Scope,
) -> Result<
    (
        std::sync::Arc<crate::Materialized>,
        rdy_graph::Graph,
        crate::lexicon::Lexicon,
    ),
    crate::RdyError,
> {
    use crate::Scope;
    use crate::read_state::Entry;
    use std::sync::Arc;
    let floating = |name: &str| st.views.get(name).is_none_or(|e| e.floats());
    let entry = match scope {
        Scope::Canon => Entry::new(None, st.canon_head, None, Arc::new(vec![])),
        Scope::View(v) if floating(v) => Entry::new(None, st.canon_head, None, Arc::new(vec![])),
        Scope::View(v) => {
            let e = &st.views[v];
            Entry::new(
                e.name.clone(),
                e.base,
                e.head.clone(),
                Arc::clone(&e.included),
            )
        }
        Scope::At(h) => Entry::new(None, Some(*h), None, Arc::new(vec![])),
        Scope::Proposal(v) => {
            let p = crate::read_state::proposal_version_in(&st.reader, v)?;
            Entry::new(None, p.canon_at, None, Arc::new(p.changes))
        }
        Scope::Inflight => panic!("the in-flight scope is not rebuilt here"),
    };
    let built = crate::read_state::build_entry(&st.reader, &st.pack, None, None, &entry, None)?;
    let graph = rdy_graph::Graph::build_with(built.m.iter(), Arc::clone(st.reader.tracking()));
    let lexicon = crate::lexicon::Lexicon::build(&st.pack, built.m.iter());
    Ok((built.m, graph, lexicon))
}
