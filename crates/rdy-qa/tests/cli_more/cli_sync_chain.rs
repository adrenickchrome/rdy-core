//! The chain rules of a clone that pulls between two rewordings, run through the real binary
//! against the loopback hub of the sync tests. It is here, not beside the other sync tests in
//! `cli`, because the CLI split takes a test written after it only in this binary.
#[allow(clippy::duplicate_mod)]
#[path = "../support/sync_hub.rs"]
mod sync_hub;

use rdy_engine::Rdy;
use rdy_qa::fixtures::land;
use serde_json::json;
use std::path::Path;
use sync_hub::*;

/// Stops the daemon of the project at `.0` when dropped, so that a failed assertion leaves none.
struct StopOnDrop<'a>(&'a Path, &'a Home);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        let _ = command(self.0, self.1, &["serve", "--stop"]).output();
    }
}

/// FAC-1317: `rdy clone`, a local rewording, a landing from elsewhere, `rdy pull`, and a second
/// rewording leave a canon chain that keeps a holder's chain rules, whichever of the first
/// change and its replay has the smaller hash. `rdy fsck` does not apply those rules to a
/// project, so the test applies them.
#[test]
fn fac1317_cli_clone_pull_and_edit_keep_the_chain_rules() {
    use rdy_qa::fixtures::write;
    let mut seen = [false; 2];
    for i in 0..64 {
        let k = kit(&["a"]);
        let (_hub_dir, mut store) = serve_copy(&k, &[]);
        let w = write(
            &mut store,
            "work",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "p", "title": "P", "doc_type": "page"}},
                {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "seed"}
            ]),
        )
        .unwrap();
        let prose = w.created["$p"].clone();
        land(&mut store, "work").unwrap();
        k.hub.serve(store.read());
        k.hub
            .set_canon(store.read().canon_head(), Some(k.proj.repo_id()));
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("clone");
        cli_ok(&k, &["clone", &hub_url(&k), dir.to_str().unwrap()]);

        // lands a rewording of the paragraph in the clone; returns its change
        let reword = |body: &str| {
            let mut mine = Rdy::open(&dir).unwrap();
            write(
                &mut mine,
                "mine",
                json!([{"op": "update", "id": prose, "body": body}]),
            )
            .unwrap();
            land(&mut mine, "mine").unwrap();
            let st = mine.read();
            let head = st.canon_head().unwrap();
            let change = st.reader().landing(&head).unwrap().changes[0];
            drop(st);
            mine.close().unwrap();
            change
        };
        let source = reword(&format!("local {i}"));
        let tip = sync_hub::land_doc(&mut store, "elsewhere");
        k.hub.serve(store.read());
        k.hub.set_canon(Some(tip), Some(k.proj.repo_id()));
        let served = StopOnDrop(&dir, &k.home);
        let pull = command(&dir, &k.home, &["--json", "pull"]).output();
        let (ok, v) = parsed(&pull.unwrap());
        assert!(ok, "{v}");
        assert_eq!(v["canon"]["status"], "pulled", "{v}");
        drop(served);
        let replay = {
            let mine = Rdy::open(&dir).unwrap();
            let st = mine.read();
            let head = st.canon_head().unwrap();
            let change = st.reader().landing(&head).unwrap().changes[0];
            drop(st);
            mine.close().unwrap();
            change
        };
        assert_ne!(source, replay);
        reword("reworded again");

        let mine = Rdy::open(&dir).unwrap();
        let st = mine.read();
        let reader = st.reader();
        let chain: Vec<_> = reader
            .tag_chain(&st.canon_head().unwrap())
            .unwrap()
            .into_iter()
            .map(|(h, l)| (h, std::sync::Arc::new(l)))
            .collect();
        rdy_store::check_holder::chain_rules("canon", &chain, &mut |_, c| {
            reader.change(c).map(|c| Some(std::sync::Arc::new(c)))
        })
        .unwrap_or_else(|e: rdy_store::StoreError| panic!("source {source}, replay {replay}: {e}"));
        seen[usize::from(source < replay)] = true;
        if seen == [true; 2] {
            return;
        }
    }
    panic!(
        "64 tries never gave both hash orders: source smaller {}, source larger {}",
        seen[1], seen[0]
    );
}
