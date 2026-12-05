//! r67036: a landing carries restatement drift's canon part around the blocks it writes
//! (`Detector::canon_seeded`), and the carried set equals a full build: the same tensions, by
//! id, kind and sides, over long restating texts with several canon versions each.
use proptest::prelude::*;
use rdy_engine::Rdy;
use rdy_engine::tensions::TensionKind;
use rdy_engine::tensions::drift::canon_blocks_examined;
use rdy_engine::tensions::set::{canon_part_runs, full_builds};
use rdy_model::BlockId;
use rdy_qa::fixtures::{cases, land, project};
use rdy_qa::tensions::*;
use serde_json::json;

/// Two sentences that blocks restate, each long enough to take part.
const SAID: [&str; 2] = [
    "Every job retries for five seconds and then reports a failure to the owner of the queue.",
    "A release waits for two approvals and for a green build before the gate lets it out.",
];

/// The text of variant `v` of sentence `s`: as said, with a shared word changed (an edit that
/// takes shared shingles out), with a sentence added (one that keeps them), restated, or
/// something else.
fn text(s: usize, v: u8) -> String {
    let said = SAID[s % 2];
    match v % 6 {
        0 => said.to_string(),
        1 => said.replace("five", "ten").replace("two", "three"),
        2 => said.replace("owner", "team").replace("green", "clean"),
        3 => format!("{said} Owners may silence it when they choose to."),
        4 => format!("In short: {said}"),
        _ => "This paragraph says something else entirely about the weather in spring.".to_string(),
    }
}

/// A landed project of six restating blocks in three docs, two per sentence and two that hold
/// both, with the set built. Returns (dir, rdy, blocks).
fn world() -> (tempfile::TempDir, Rdy, Vec<BlockId>) {
    let (d, mut r) = project();
    let mut ops = vec![];
    for doc in 0..3 {
        ops.push(
            json!({"op": "create", "type": "doc", "id": format!("$d{doc}"),
            "fields": {"name": format!("d{doc}"), "title": format!("D{doc}"), "doc_type": "page"}}),
        );
    }
    for i in 0..6 {
        let body = if i >= 4 {
            format!("{} {}", text(0, 0), text(1, 0))
        } else {
            text(i, (i / 2) as u8 * 4)
        };
        ops.push(
            json!({"op": "create", "type": "prose", "id": format!("$b{i}"),
            "parent": format!("$d{}", i % 3), "body": body}),
        );
    }
    let w = put(&mut r, "seed", json!(ops));
    land(&mut r, "seed").unwrap();
    let blocks = (0..6).map(|i| created(&w, &format!("$b{i}"))).collect();
    r.read().tensions().unwrap();
    (d, r, blocks)
}

/// The published state's set equals a full build (by id, kind and sides), and so does its
/// canon part.
fn same_as_rebuilt(r: &Rdy) -> Result<(), String> {
    let st = r.read();
    let set = st.tensions().map_err(|e| e.to_string())?;
    let full = st.tensions_rebuilt().map_err(|e| e.to_string())?;
    let key = |t: &rdy_engine::tensions::Tension| (t.id, t.kind, t.sides.clone());
    let a: Vec<_> = set.iter().map(|t| key(t)).collect();
    let b: Vec<_> = full.iter().map(|t| key(t)).collect();
    if a != b {
        return Err(format!("carried {a:#?}\nrebuilt {b:#?}"));
    }
    let a: Vec<_> = set.iter().collect();
    let b: Vec<_> = full.iter().collect();
    if a != b {
        return Err(format!("carried {a:#?}\nrebuilt {b:#?}"));
    }
    let mut canon: Vec<_> = st.canon_tensions().map_err(|e| e.to_string())?;
    let mut rebuilt = st.canon_tensions_rebuilt().map_err(|e| e.to_string())?;
    canon.sort_by_key(|t| t.id);
    rebuilt.sort_by_key(|t| t.id);
    if canon != rebuilt {
        return Err(format!("canon {canon:#?}\nrebuilt {rebuilt:#?}"));
    }
    Ok(())
}

/// The canon drifts of the published state.
fn canon_drifts(r: &Rdy) -> usize {
    of_kind(r, TensionKind::RestatementDrift)
        .iter()
        .filter(|t| has_canon(t) && change_sides(t).is_empty())
        .count()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(16), ..ProptestConfig::default() })]
    /// Each landing edits one or two restating blocks to a variant of their text: the set it
    /// carries equals a rebuild, and no landing runs the canon part in full.
    #[test]
    fn r67036_a_landing_carries_the_same_drift_as_a_rebuild(
        steps in proptest::collection::vec((0usize..6, 0u8..6, proptest::option::of((0usize..6, 0u8..6))), 1..10)
    ) {
        let (_d, mut r, blocks) = world();
        for (i, (b, v, also)) in steps.into_iter().enumerate() {
            let view = format!("v{i}");
            let mut ops = vec![json!({"op": "update", "id": blocks[b].to_string(), "body": text(b, v)})];
            if let Some((c, w)) = also.filter(|(c, _)| *c != b) {
                ops.push(json!({"op": "update", "id": blocks[c].to_string(), "body": text(c, w)}));
            }
            if try_put(&mut r, &view, json!(ops)).is_err() {
                continue;
            }
            let (runs, builds) = (canon_part_runs(), full_builds());
            land(&mut r, &view).unwrap();
            prop_assert_eq!(r.read().tensions_carried(), Some(true), "step {} carried", i);
            prop_assert_eq!(canon_part_runs() - runs, 0, "step {} ran the canon part in full", i);
            prop_assert_eq!(full_builds() - builds, 0, "step {} built the whole set", i);
            prop_assert_eq!(same_as_rebuilt(&r), Ok(()), "step {}", i);
        }
    }
}

/// Several canon versions of each block, landed one by one: the canon drifts open and close as
/// a rebuild finds them, and each landing examines the blocks it writes and the blocks that
/// restate them, never every block of canon.
#[test]
fn r67036_canon_drift_carries_over_several_versions() {
    let (_d, mut r, blocks) = world();
    // blocks that restate nothing, so canon has more blocks than any landing reaches
    let mut filler = vec![json!({"op": "create", "type": "doc", "id": "$f",
        "fields": {"name": "filler", "title": "Filler", "doc_type": "page"}})];
    filler.extend((0..40).map(|i| {
        json!({"op": "create", "type": "prose", "parent": "$f",
        "body": format!("Filler paragraph number {i} talks about its own topic {i} alone here.")})
    }));
    put(&mut r, "filler", json!(filler));
    land(&mut r, "filler").unwrap();
    // an edit that lands: the run around it builds canon's shingle index once (no landing
    // before it edited a block that takes part, so nothing built it), and each landing after
    // it carries the index
    put(&mut r, "warm", upd(&blocks[5], &text(5, 3)));
    land(&mut r, "warm").unwrap();
    r.read().tensions().unwrap();
    let mut opened = 0;
    for (i, (b, v)) in [
        (0, 1),
        (2, 2),
        (1, 3),
        (0, 0),
        (4, 1),
        (3, 1),
        (0, 2),
        (5, 5),
    ]
    .into_iter()
    .enumerate()
    {
        let view = format!("v{i}");
        put(&mut r, &view, upd(&blocks[b], &text(b, v)));
        let examined = canon_blocks_examined();
        let runs = canon_part_runs();
        land(&mut r, &view).unwrap();
        assert_eq!(r.read().tensions_carried(), Some(true), "step {i} carried");
        let examined = canon_blocks_examined() - examined;
        assert_eq!(canon_part_runs() - runs, 0, "step {i} ran the canon part");
        // the written block, the shingle index's entry for it, and its candidates (at most the
        // five other restating blocks) per older version read: far fewer than the 47 blocks
        // that take part, which a full run takes as x one by one
        assert!(examined <= 20, "step {i} examined {examined} canon blocks");
        same_as_rebuilt(&r).unwrap();
        opened = opened.max(canon_drifts(&r));
    }
    assert!(opened > 0, "some canon drift opened");
}
