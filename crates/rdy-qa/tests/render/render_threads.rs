//! A site is the same bytes whichever number of threads builds its pages: the pages are built
//! on the render workers and merged in page order, so the thread count never shows in a file.
use rdy_engine::testkit::{
    DENSE_BLOCKS_PER_DOC, DENSE_DECISIONS_PER_ENTITY, DENSE_DOCS, DENSE_ENTITIES, generate_dense,
};
use rdy_engine::{Rdy, Scope};
use rdy_model::Hash;
use rdy_qa::golden;
use std::path::Path;

/// The thread counts every site is built at.
const THREADS: [usize; 3] = [1, 2, 8];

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

/// The files of the site of `scope`, built on `threads` threads at the fixtures' time.
fn site_at(r: &Rdy, scope: &Scope, threads: usize) -> Vec<(String, Vec<u8>)> {
    let out = tempfile::tempdir().expect("tempdir");
    let site = out.path().join("site");
    let _clock = golden::fixture_clock();
    rdy_render::with_render_threads(threads, || {
        rdy_render::render_site(&r.read(), scope, &site).expect("render")
    });
    files(&site)
}

/// The site of `scope` is the same files at every thread count of [`THREADS`].
#[track_caller]
fn same_at_every_count(name: &str, r: &Rdy, scope: &Scope) {
    let one = site_at(r, scope, THREADS[0]);
    assert!(
        one.iter().filter(|(p, _)| p.ends_with(".html")).count() > 1,
        "{name}: guard, the site has pages"
    );
    for threads in &THREADS[1..] {
        let other = site_at(r, scope, *threads);
        let paths = |f: &[(String, Vec<u8>)]| f.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
        assert_eq!(
            paths(&other),
            paths(&one),
            "{name}: the paths at {threads} threads"
        );
        for ((path, a), (_, b)) in one.iter().zip(&other) {
            assert!(
                a == b,
                "{name}: {path} differs at {threads} threads ({} and {} bytes, digests {} and {})",
                a.len(),
                b.len(),
                Hash::of(a),
                Hash::of(b)
            );
        }
    }
}

#[test]
fn r66015_site_bytes_equal_at_1_2_and_8_threads() {
    // the dense fixture: many decisions per block, so every page has a long why trail
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("dense");
    std::fs::create_dir_all(&proj).expect("mkdir");
    generate_dense(
        &proj,
        DENSE_DOCS,
        DENSE_BLOCKS_PER_DOC,
        DENSE_ENTITIES,
        DENSE_DECISIONS_PER_ENTITY,
    );
    let r = Rdy::open(&proj).expect("open");
    same_at_every_count("dense", &r, &Scope::Canon);
    drop(r);

    // every golden fixture: the golden project's canon, frozen tag and view sites (its
    // diagrams, figures, terms and questions), and the other projects the render areas pin
    let (_d, r, _ids) = golden::project();
    let landing: Hash = r.read().versions().expect("versions")[0]
        .landing
        .parse()
        .expect("a landing hash");
    same_at_every_count("golden canon", &r, &Scope::Canon);
    same_at_every_count("golden frozen", &r, &Scope::At(landing));
    same_at_every_count("golden view", &r, &Scope::View("editing".into()));
    let (_d, r, _s) = golden::retired_reference();
    same_at_every_count("disagree", &r, &Scope::Canon);
    let (_d, r) = golden::hostile();
    same_at_every_count("hostile", &r, &Scope::Canon);
    let (_d, r) = golden::generated_tree();
    same_at_every_count("generated tree", &r, &Scope::Canon);
    let (_d, r) = golden::tree_site();
    same_at_every_count("tree", &r, &Scope::Canon);
    let (_d, r, _ids) = golden::site_with_decision();
    same_at_every_count("wallets", &r, &Scope::Canon);
    let (_d, r, _ids) = golden::every_type_site();
    same_at_every_count("every type", &r, &Scope::Canon);
}
