//! wx8c: the project entry points take the start lock once at the outer call and borrow it
//! inside. A direct open (project, holder, follower), a daemon start (which takes the same
//! guard) and a load or seed never reach the gap between a store's close and its reopen. A
//! cancelled entry point lets its guard go and leaves no run state it made.
use rdy_engine::follower::{FollowerCore, seed};
use rdy_engine::load::{PlaceStep, load, with_placement_hook_for_tests};
use rdy_engine::{E_LOCKED, Rdy, RdyError, Session, WriteRequest};
use rdy_model::{RepoId, Role};
use rdy_store::root_lock::{RootLock, canonical_root};
use rdy_store::start_lock::StartGuard;
use serde_json::json;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

fn session(role: Role) -> Session {
    Session::human("human:founder".into(), role).unwrap()
}

/// A landed project in `base/p`, closed, and its dump.
fn dumped(base: &Path) -> PathBuf {
    let mut r = Rdy::init(&base.join("p"), "rdy-standard").unwrap();
    let ops =
        json!([{"op": "create", "type": "doc", "fields": {"title": "T", "doc_type": "page"}}]);
    r.write(
        &session(Role::Writer),
        WriteRequest {
            view: "work".into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: String::new(),
        },
    )
    .unwrap();
    let p = r
        .propose(&session(Role::Writer), "work", "T", Some("test summary"))
        .unwrap();
    r.land(&session(Role::Approver), &p.id).unwrap();
    let dump = base.join("p.rdydump");
    r.read().dump(&dump).unwrap();
    r.close().unwrap();
    dump
}

fn refused<T>(what: &str, r: Result<T, RdyError>) -> RdyError {
    match r {
        Ok(_) => panic!("{what}: the entry point passed"),
        Err(e) => e,
    }
}

/// Whether the start lock of the project at `root` is held (what a daemon start tries first).
fn start_held(root: &Path) -> bool {
    StartGuard::try_take(&root.join(".rdy")).unwrap().is_none()
}

#[test]
fn wx8c_direct_open_and_daemon_start_cannot_steal_the_gap() {
    let base = tempfile::tempdir().unwrap();
    let dump = dumped(base.path());
    let to = base.path().join("loaded");
    let at = to.clone();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&seen);
    let hook = move |step: PlaceStep| {
        log.borrow_mut().push(step);
        // a daemon start takes this guard before it opens anything
        assert!(start_held(&at), "{step:?}: the start lock is free");
        let project = refused(&format!("{step:?} open"), Rdy::open(&at));
        let holder = refused(&format!("{step:?} holder"), Rdy::open_holder(&at));
        let follower = refused(&format!("{step:?} follower"), FollowerCore::open(&at));
        if step != PlaceStep::Closed {
            // before the rename the project has no store to open and says so first
            assert_eq!(project.code, E_LOCKED, "{step:?}: {project:?}");
        }
        assert_eq!(holder.code, E_LOCKED, "{step:?}: {holder:?}");
        assert_eq!(follower.code, E_LOCKED, "{step:?}: {follower:?}");
        Ok(())
    };
    with_placement_hook_for_tests(hook, || load(&dump, &to).unwrap());
    assert_eq!(
        *seen.borrow(),
        [
            PlaceStep::Closed,
            PlaceStep::Renamed,
            PlaceStep::Reopened,
            PlaceStep::Checked
        ]
    );
    // the load is over: nothing holds the lock, and the store opens
    assert!(!start_held(&to));
    Rdy::open(&to).unwrap().close().unwrap();
}

#[test]
fn wx8c_holder_and_follower_seed_borrow_the_install_guard() {
    let base = tempfile::tempdir().unwrap();
    let dump = dumped(base.path());

    // a follower seed installs its store under one guard held through every step
    let follower = base.path().join("f");
    let at = follower.clone();
    let steps = Rc::new(RefCell::new(0));
    let count = Rc::clone(&steps);
    let hook = move |step: PlaceStep| {
        *count.borrow_mut() += 1;
        assert!(start_held(&at), "{step:?}: the seed's start lock is free");
        Ok(())
    };
    with_placement_hook_for_tests(hook, || seed(&dump, &follower).unwrap());
    assert_eq!(*steps.borrow(), 4);
    assert!(!start_held(&follower));

    // a caller that holds the guard opens a follower and a holder under it
    let holder = base.path().join("h");
    Rdy::create_holder(&holder, RepoId([3; 16]))
        .unwrap()
        .close()
        .unwrap();
    for root in [&follower, &holder] {
        let start = StartGuard::try_take(&root.join(".rdy")).unwrap().unwrap();
        let plain = if root == &follower {
            refused("follower", FollowerCore::open(root))
        } else {
            refused("holder", Rdy::open_holder(root))
        };
        assert_eq!(plain.code, E_LOCKED, "{plain:?}");
        if root == &follower {
            let core = FollowerCore::open_under_start(root, &start).unwrap();
            drop(core);
        } else {
            Rdy::open_holder_under_start(root, &start)
                .unwrap()
                .close()
                .unwrap();
        }
        // the borrow took nothing: the guard still stands, then frees
        assert!(start.guards(&root.join(".rdy")));
        drop(start);
        assert!(!start_held(root));
    }

    // the guard of another project borrows nowhere
    let other = StartGuard::try_take(&follower.join(".rdy"))
        .unwrap()
        .unwrap();
    let e = refused("holder", Rdy::open_holder_under_start(&holder, &other));
    assert_eq!(e.code, E_LOCKED, "{e:?}");
    let e = refused("follower", FollowerCore::open_under_start(&holder, &other));
    assert_eq!(e.code, E_LOCKED, "{e:?}");
}

#[test]
fn wx8c_cancelled_entry_point_releases_its_guard() {
    let base = tempfile::tempdir().unwrap();
    let dump = dumped(base.path());
    let project = base.path().join("p");
    let holder = base.path().join("h");
    Rdy::create_holder(&holder, RepoId([4; 16]))
        .unwrap()
        .close()
        .unwrap();
    let follower = base.path().join("f");
    seed(&dump, &follower).unwrap();

    let no_run = |root: &Path| !root.join(".rdy/run").exists();
    // each refusal comes after the entry point took its guard
    let cases: Vec<(&str, PathBuf, RdyError)> = vec![
        ("holder open of a project", project.clone(), {
            refused("holder open", Rdy::open_holder(&project))
        }),
        ("follower open of a project", project.clone(), {
            refused("follower open", FollowerCore::open(&project))
        }),
        ("holder create over a store", project.clone(), {
            refused("create", Rdy::create_holder(&project, RepoId([5; 16])))
        }),
        ("holder create over a holder", holder.clone(), {
            refused("create", Rdy::create_holder(&holder, RepoId([6; 16])))
        }),
        ("follower open of a holder", holder.clone(), {
            refused("follower open", FollowerCore::open(&holder))
        }),
        ("project init over a project", project.clone(), {
            refused("init", Rdy::init(&project, "rdy-standard"))
        }),
    ];
    for (what, root, e) in cases {
        assert_ne!(
            e.code, E_LOCKED,
            "{what}: refused for the wrong reason: {e:?}"
        );
        assert!(no_run(&root), "{what}: the refused entry left run state");
        assert!(
            !start_held(&root),
            "{what}: the refused entry kept its guard"
        );
        std::fs::remove_dir_all(root.join(".rdy/run")).unwrap();
    }
    // the stores are untouched and open as before
    Rdy::open(&project).unwrap().close().unwrap();
    Rdy::open_holder(&holder).unwrap().close().unwrap();
    drop(FollowerCore::open(&follower).unwrap());
}

/// The names in the `.rdy/run` of the project at `root` and the record's bytes.
fn run_state(root: &Path) -> (Option<Vec<String>>, Option<Vec<u8>>) {
    let names = std::fs::read_dir(root.join(".rdy/run")).ok().map(|d| {
        let mut n: Vec<String> = d
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    });
    (
        names,
        rdy_engine::transition_cache::record_bytes_for_tests(root),
    )
}

/// r6904: entry points refused while a daemon's start holds the start lock, and entry points
/// refused after they took it themselves, leave the run state that stood: the start lock's
/// file, the record's bytes, no new name. The daemon's guard still guards.
#[test]
fn r6904_failed_entry_preserves_another_entrys_lock_and_record() {
    let base = tempfile::tempdir().unwrap();
    let dump = dumped(base.path());
    let project = base.path().join("p");
    // the run state a daemon's start leaves, and a record a direct batch replaced
    let start = StartGuard::try_take(&project.join(".rdy"))
        .unwrap()
        .unwrap();
    start.make_record_file().unwrap();
    drop(start);
    let mut r = Rdy::open(&project).unwrap();
    let ops =
        json!([{"op": "create", "type": "doc", "fields": {"title": "U", "doc_type": "page"}}]);
    r.write(
        &session(Role::Writer),
        WriteRequest {
            view: "work".into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: String::new(),
        },
    )
    .unwrap();
    r.close().unwrap();
    let before = run_state(&project);
    assert!(
        before.1.as_ref().is_some_and(|b| !b.is_empty()),
        "the batch replaced the record: {before:?}"
    );

    // a daemon's start holds the lock
    let daemon = StartGuard::try_take(&project.join(".rdy"))
        .unwrap()
        .unwrap();
    let e = refused("open", Rdy::open(&project));
    assert_eq!(e.code, E_LOCKED, "{e:?}");
    let cases: Vec<(&str, RdyError)> = vec![
        ("holder open", refused("holder", Rdy::open_holder(&project))),
        (
            "follower open",
            refused("follower", FollowerCore::open(&project)),
        ),
        ("init", refused("init", Rdy::init(&project, "rdy-standard"))),
        ("load", refused("load", load(&dump, &project))),
    ];
    for (what, _) in &cases {
        assert_eq!(
            run_state(&project),
            before,
            "{what}, while a start holds the lock"
        );
    }
    assert!(
        daemon.guards(&project.join(".rdy")),
        "the start's guard was lost"
    );
    drop(daemon);

    // refused after the entry took the lock itself
    let cases: Vec<(&str, RdyError)> = vec![
        ("holder open", refused("holder", Rdy::open_holder(&project))),
        (
            "follower open",
            refused("follower", FollowerCore::open(&project)),
        ),
        (
            "holder create",
            refused("create", Rdy::create_holder(&project, RepoId([7; 16]))),
        ),
        ("init", refused("init", Rdy::init(&project, "rdy-standard"))),
        ("load", refused("load", load(&dump, &project))),
    ];
    for (what, e) in &cases {
        assert_ne!(
            e.code, E_LOCKED,
            "{what}: refused for the wrong reason: {e:?}"
        );
        assert_eq!(run_state(&project), before, "{what}");
    }
    assert!(!start_held(&project), "a refused entry kept the lock");
}

/// Whether another taker is refused the root lock of the project at `root` (a handle holds it).
fn root_held(root: &Path) -> bool {
    RootLock::try_take(&canonical_root(root)).unwrap().is_none()
}

/// D-BHHAH: an init writes a store, so it takes the project's root lock as every writable open
/// does. With another handle holding it, whatever stands at `.rdy`, the init is `E_LOCKED` and
/// places nothing. With it free, the init works and its handle holds the lock for its life.
#[test]
fn bhhah_init_takes_the_root_lock_and_holds_it_for_the_handle() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir(&p).unwrap();
    let held = RootLock::try_take(&canonical_root(&p)).unwrap().unwrap();
    let e = refused("init", Rdy::init(&p, "rdy-standard"));
    assert_eq!(e.code, E_LOCKED, "{e:?}");
    assert_eq!(
        std::fs::read_dir(&p).unwrap().count(),
        0,
        "the refused init placed nothing"
    );
    drop(held);

    let r = Rdy::init(&p, "rdy-standard").unwrap();
    assert!(root_held(&p), "the init's handle holds the root lock");
    r.close().unwrap();
    assert!(!root_held(&p), "the close frees it");
    // a daemon's open of a project is the one writable open that takes none (its bind does)
    let start = StartGuard::try_take(&p.join(".rdy")).unwrap().unwrap();
    let r = Rdy::open_under_start(&p, &start).unwrap();
    assert!(!root_held(&p), "a daemon's open takes none");
    r.close().unwrap();
    drop(start);
    let r = Rdy::open(&p).unwrap();
    assert!(root_held(&p), "every other writable open holds it");
    drop(r);
    assert!(!root_held(&p));
}

/// D-BHHAH: a writer whose `.rdy` was removed under it still holds the root lock, so an init of
/// the same root is refused until that writer ends, and places nothing.
#[test]
fn bhhah_init_is_refused_while_a_writer_of_a_removed_rdy_lives() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    let old = Rdy::init(&p, "rdy-standard").unwrap();
    std::fs::remove_dir_all(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    let e = refused("init", Rdy::init(&p, "rdy-standard"));
    assert_eq!(e.code, E_LOCKED, "{e:?}");
    assert_eq!(std::fs::read_dir(&p).unwrap().count(), 0, "nothing placed");
    // the old writer's `.rdy` is gone: it is not closed here (the path may hold another store)
    std::mem::forget(old);
}
