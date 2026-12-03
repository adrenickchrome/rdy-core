//! The dense fixture (`testkit::generate_dense`): a project whose blocks describe entities that
//! many accepted decisions affect, so the why trail fans out as it does in a decision-heavy
//! corpus. The pinned site digest is the oracle for the render speed-ups: they change no byte.
use rdy_engine::testkit::{
    DENSE_BLOCKS_PER_DOC, DENSE_DECISIONS_PER_ENTITY, DENSE_DOCS, DENSE_ENTITIES, generate_dense,
};
use rdy_engine::{Rdy, Scope};
use rdy_graph::{GoverningCache, GoverningStatuses};
use rdy_model::Hash;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The default fixture in a temp directory. The project directory has a fixed name, because the
/// site takes its name from it.
fn dense() -> (tempfile::TempDir, PathBuf, Vec<String>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("dense");
    std::fs::create_dir_all(&proj).expect("mkdir");
    let docs = generate_dense(
        &proj,
        DENSE_DOCS,
        DENSE_BLOCKS_PER_DOC,
        DENSE_ENTITIES,
        DENSE_DECISIONS_PER_ENTITY,
    );
    (tmp, proj, docs)
}

/// Every file under `root`: its path from `root` with `/` separators, and its bytes, sorted.
fn files(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = vec![];
    let mut dirs = vec![root.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).expect("read dir") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                dirs.push(p);
            } else {
                let name: Vec<_> = p
                    .strip_prefix(root)
                    .expect("under the root")
                    .components()
                    .map(|c| c.as_os_str().to_str().expect("a UTF-8 name").to_string())
                    .collect();
                out.push((name.join("/"), std::fs::read(&p).expect("read")));
            }
        }
    }
    out.sort();
    out
}

/// The BLAKE3 digest of `files`: each path and each content after its length.
fn digest(files: &[(String, Vec<u8>)]) -> String {
    let mut all = vec![];
    for (path, bytes) in files {
        for piece in [path.as_bytes(), bytes] {
            all.extend_from_slice(&(piece.len() as u64).to_le_bytes());
            all.extend_from_slice(piece);
        }
    }
    Hash::of(&all).to_string()
}

/// The store's record: the digest of every file of the store directory but the derived index and
/// the lock, which hold no record.
fn store_digest(proj: &Path) -> String {
    let r = Rdy::open(proj).expect("open");
    let dir = r.store().dir().to_path_buf();
    drop(r);
    let record: Vec<_> = files(&dir.join("segments"));
    assert!(!record.is_empty(), "no log segments in {}", dir.display());
    digest(&record)
}

#[test]
fn r6601_dense_fixture_has_the_shape() {
    let (_a, proj, docs) = dense();
    assert_eq!(docs.len(), DENSE_DOCS);
    let r = Rdy::open(&proj).expect("open");
    let st = r.read();
    let m = st.materialized(&Scope::Canon).expect("canon");
    let blocks = m.iter().count();
    let links: usize = m
        .iter()
        .map(|b| b.links.values().map(Vec::len).sum::<usize>())
        .sum();
    let of = |t: &str| m.iter().filter(|b| b.block_type == t).count();
    let decisions: Vec<_> = m.iter().filter(|b| b.block_type == "decision").collect();
    assert!(
        decisions
            .iter()
            .all(|b| b.field_str("status") == Some("accepted")),
        "every decision is accepted"
    );
    assert!((4_500..=5_500).contains(&blocks), "{blocks} blocks");
    assert!((30_000..=34_000).contains(&links), "{links} links");
    assert_eq!(of("entity"), DENSE_ENTITIES);
    assert!(
        (1_350..=1_500).contains(&decisions.len()),
        "{} decisions",
        decisions.len()
    );
    assert!(of("requirement") > 3 * of("prose") && of("prose") > 0);

    // one to three entities per requirement and prose block, and the decisions that reach each
    // such block only through them
    let g = st.graph(&Scope::Canon).expect("graph");
    let entities: BTreeSet<_> = m
        .iter()
        .filter(|b| b.block_type == "entity")
        .map(|b| b.id.clone())
        .collect();
    let mut cache = GoverningCache::default();
    let (mut describing, mut routed, mut spread) = (0usize, 0usize, BTreeSet::new());
    for b in m
        .iter()
        .filter(|b| b.block_type == "requirement" || b.block_type == "prose")
    {
        let id = &b.id;
        let targets = b.links.get("describes").map_or(0, Vec::len);
        assert!((1..=3).contains(&targets), "{id} describes {targets}");
        spread.insert(targets);
        describing += 1;
        routed += g
            .governing_routes(
                id,
                GoverningStatuses::All,
                |t| entities.contains(t),
                &mut cache,
            )
            .iter()
            .filter(|r| r.entity.is_some())
            .count();
    }
    assert_eq!(describing, DENSE_DOCS * DENSE_BLOCKS_PER_DOC);
    assert_eq!(spread, BTreeSet::from([1, 2, 3]));
    let mean = routed / describing;
    assert!(
        (80..=90).contains(&mean),
        "{mean} entity-routed decisions per block"
    );
    drop((g, m, st));
    drop(r);

    let (_b, again, docs_again) = dense();
    assert_eq!(docs, docs_again);
    assert_eq!(store_digest(&proj), store_digest(&again));
}

/// The time the site is rendered at: 1 December 2026, 09:00 UTC.
#[cfg(not(windows))]
const RENDER_MS: i64 = 1_796_115_600_000;

/// The digest of the default fixture's canon site, captured before any render speed-up.
#[cfg(not(windows))]
const SITE_DIGEST: &str = "3377fbeb9ff1af5903aa494498cf2f7d9bc65fb6fee179ba8b6383d5b7e7dbff";

#[cfg(not(windows))]
#[test]
fn r6601_dense_site_digest_is_pinned() {
    let (_a, proj, _) = dense();
    let r = Rdy::open(&proj).expect("open");
    let out = tempfile::tempdir().expect("tempdir");
    let site = out.path().join("site");
    let _clock = rdy_engine::pin_clock(RENDER_MS);
    rdy_render::render_site(&r.read(), &Scope::Canon, &site).expect("render");
    assert_eq!(digest(&files(&site)), SITE_DIGEST);
}
