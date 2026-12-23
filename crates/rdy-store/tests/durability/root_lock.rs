#![cfg(unix)]
// Unix only: a lock file and a `.rdy` are removed and replaced under open handles, and the modes and
// owners of the lock directory are Unix's.
//! The project's root lock and the writer guard (D-BHHAH, ISSUE-1551). The root lock lives outside
//! `.rdy`, keyed by the canonical project root, so a `.rdy` that is removed or replaced under a
//! live writer does not free the project. The guard makes such a writer refuse every write, so a
//! late write never opens a segment in another store.
use rdy_store::layout::{self, STORE_DIR};
use rdy_store::root_lock::{
    PrivateDirError, RootLock, canonical_root, ensure_private_dir_as, lock_dir_in, lock_path,
    project_hash,
};
use rdy_store::{Store, StoreError};
use std::fs;
use std::path::{Path, PathBuf};

/// A project root with a store in its `.rdy`, created and closed.
fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let root = canonical_root(d.path());
    let rdy = root.join(".rdy");
    std::fs::create_dir(&rdy).unwrap();
    layout::create_project_store(&rdy).unwrap().close().unwrap();
    (d, root, rdy)
}

/// The names under `dir`, sorted; empty when it is not there.
fn names(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

fn lost(e: &StoreError) -> bool {
    matches!(e, StoreError::Io(io) if io.to_string().contains("removed, moved or replaced"))
}

/// A writer whose `.rdy` was removed refuses its next write, and makes nothing at its path.
#[test]
fn a_writer_refuses_a_write_after_its_rdy_was_removed() {
    let (_d, _root, rdy) = project();
    let mut store = Store::open(&rdy.join(STORE_DIR)).unwrap();
    store.set_segment_max(1);
    store.put_blob(b"before").unwrap();
    assert!(!store.writer_lost());

    std::fs::remove_dir_all(&rdy).unwrap();
    assert!(store.writer_lost(), "the loss is seen without a write");
    let e = store.put_blob(b"after").unwrap_err();
    assert!(lost(&e), "{e}");
    assert!(!rdy.exists(), "the refused write made nothing at the path");
    // it stops: the next write is refused too
    assert!(lost(&store.put_blob(b"again").unwrap_err()));
    // the path may hold another project now: no close, no drop of the old handle
    std::mem::forget(store);
}

/// A writer whose `.rdy` was replaced by another one lands no segment in the other's store.
#[test]
fn a_writer_lands_no_segment_in_the_store_that_replaced_its_own() {
    let (_d, _root, rdy) = project();
    let mut store = Store::open(&rdy.join(STORE_DIR)).unwrap();
    // every write starts a segment, opened by the store's path
    store.set_segment_max(1);
    store.put_blob(b"before").unwrap();

    std::fs::rename(&rdy, rdy.with_file_name(".rdy-old")).unwrap();
    std::fs::create_dir(&rdy).unwrap();
    layout::create_project_store(&rdy).unwrap().close().unwrap();
    let segments = rdy.join(STORE_DIR).join("segments");
    let placed = names(&segments);
    assert!(!placed.is_empty());

    let e = store.put_blob(b"late write").unwrap_err();
    assert!(lost(&e), "{e}");
    assert_eq!(
        names(&segments),
        placed,
        "the late write opened a segment in the new store"
    );
    // the new store holds nothing of the old writer
    let new = Store::open(&rdy.join(STORE_DIR)).unwrap();
    assert!(
        !new.has(&rdy_model::Hash::of(b"late write"))
            .unwrap_or(false)
    );
    drop(new);
    std::mem::forget(store);
}

/// A writer whose store directory alone moved, with `.rdy` standing, is lost too.
#[test]
fn a_writer_refuses_a_write_after_its_store_moved_aside() {
    let (_d, root, rdy) = project();
    let mut store = Store::open(&rdy.join(STORE_DIR)).unwrap();
    store.set_segment_max(1);
    std::fs::rename(rdy.join(STORE_DIR), root.join("store-aside")).unwrap();
    let e = store.put_blob(b"after").unwrap_err();
    assert!(lost(&e), "{e}");
    assert!(!rdy.join(STORE_DIR).exists());
    std::mem::forget(store);
}

/// A store that is not at `<root>/.rdy/store` has no project to lose.
#[test]
fn a_store_outside_the_project_layout_is_not_guarded() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("plain");
    Store::create(&dir).unwrap().close().unwrap();
    let mut store = Store::open(&dir).unwrap();
    store.put_blob(b"x").unwrap();
    assert!(!store.writer_lost());
    // taking the root lock is a no-op for it
    store.hold_root_lock().unwrap();
    store.close().unwrap();
}

/// A writable open takes the root lock for the life of its handle, and a second holder of the
/// project's root lock is refused with `Locked`.
#[test]
fn a_writable_open_holds_the_root_lock_until_it_closes() {
    let (_d, root, rdy) = project();
    let mut store = Store::open(&rdy.join(STORE_DIR)).unwrap();
    // a raw open takes none: the engine asks for it on each open that is not a daemon's
    assert!(RootLock::try_take(&root).unwrap().is_some());
    store.hold_root_lock().unwrap();
    assert!(
        RootLock::try_take(&root).unwrap().is_none(),
        "the writer holds the root lock"
    );
    // asking again changes nothing
    store.hold_root_lock().unwrap();
    store.close().unwrap();
    assert!(
        RootLock::try_take(&root).unwrap().is_some(),
        "the close frees the root lock"
    );
}

/// A writer is refused while another process holds the project's root lock, whatever `.rdy`
/// stands there.
#[test]
fn a_writable_open_is_locked_while_another_holds_the_root_lock() {
    let (_d, root, rdy) = project();
    let held = RootLock::try_take(&root).unwrap().unwrap();
    let mut store = Store::open(&rdy.join(STORE_DIR)).unwrap();
    match store.hold_root_lock() {
        Err(StoreError::Locked(_)) => {}
        other => panic!("expected Locked, got {other:?}"),
    }
    drop(held);
    store.hold_root_lock().unwrap();
    store.close().unwrap();
}

/// A read-only open never takes the root lock.
#[test]
fn a_read_only_open_does_not_take_the_root_lock() {
    let (_d, root, rdy) = project();
    let mut store = Store::open_source_read_only(&rdy.join(STORE_DIR)).unwrap();
    store.hold_root_lock().unwrap();
    assert!(
        RootLock::try_take(&root).unwrap().is_some(),
        "a read-only handle holds no root lock"
    );
    // and one that another holds does not refuse it
    let held = RootLock::try_take(&root).unwrap().unwrap();
    store.hold_root_lock().unwrap();
    drop(held);
    drop(store);
}

/// A root of its own: the lock path is keyed by the root's hash, so tests never meet.
fn lock_root() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let root = canonical_root(d.path());
    (d, root)
}

#[test]
fn root_lock_is_keyed_by_the_hash_of_the_root_and_refuses_a_second_take() {
    let (_d, root) = lock_root();
    let path = lock_path(&root).unwrap();
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        format!("{}.lock", project_hash(&root))
    );
    let held = RootLock::try_take(&root).unwrap().expect("a free lock");
    assert_eq!(held.path(), path);
    assert!(held.is_current());
    assert!(
        RootLock::try_take(&root).unwrap().is_none(),
        "a second take is refused while the first holds it"
    );
    drop(held);
    assert!(
        path.exists(),
        "rdy never deletes the lock file: it stays after a release"
    );
    assert!(RootLock::try_take(&root).unwrap().is_some());
}

#[test]
fn root_lock_of_another_root_is_another_lock() {
    let (_a, a) = lock_root();
    let (_b, b) = lock_root();
    let _held = RootLock::try_take(&a).unwrap().unwrap();
    assert!(RootLock::try_take(&b).unwrap().is_some());
}

/// The identity check: a lock whose file was unlinked or replaced after the take is not
/// current, so it is detected as not held.
#[test]
fn root_lock_whose_file_was_unlinked_or_replaced_is_not_current() {
    let (_d, root) = lock_root();
    let path = lock_path(&root).unwrap();
    let held = RootLock::try_take(&root).unwrap().unwrap();
    let id = held.file_id().unwrap();
    // a /tmp cleaner unlinks it
    fs::remove_file(&path).unwrap();
    assert!(!held.is_current(), "an unlinked lock file is not current");
    // and another process takes the name over, the old holder still locked on nothing
    let other = RootLock::try_take(&root)
        .unwrap()
        .expect("the new file is free");
    assert_ne!(other.file_id().unwrap(), id);
    assert!(other.is_current());
    assert!(!held.is_current(), "a replaced lock file is not current");
    // the replacement is held for real: no third taker
    assert!(RootLock::try_take(&root).unwrap().is_none());
}

/// A lock on a file that was unlinked is a lock on nothing: it keeps no one out of the file
/// that stands at the name now.
#[test]
fn root_lock_on_an_unlinked_file_blocks_no_one() {
    let (_d, root) = lock_root();
    let path = lock_path(&root).unwrap();
    // a file left by an earlier run, then unlinked behind a first holder's back
    let first = RootLock::try_take(&root).unwrap().unwrap();
    fs::remove_file(&path).unwrap();
    // the first lock is on nothing now: a take gets the new file at the name
    let taken = RootLock::try_take(&root)
        .unwrap()
        .expect("not blocked by a lock on nothing");
    assert!(taken.is_current());
    drop(first);
}

/// With a runtime directory the lock lives in `<runtime>/rdy`; without one, in the user-only
/// `/tmp/rdy-<uid>` that the short sockets use. Both are private to the user.
#[test]
fn root_lock_dir_follows_the_runtime_directory_else_tmp() {
    use std::os::unix::fs::PermissionsExt;
    let runtime = tempfile::tempdir().unwrap();
    let in_runtime = lock_dir_in(Some(runtime.path())).unwrap();
    assert_eq!(in_runtime, runtime.path().join("rdy"));
    let mode = |dir: &Path| fs::metadata(dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&in_runtime), 0o700);

    let in_tmp = lock_dir_in(None).unwrap();
    assert_eq!(
        in_tmp,
        Path::new("/tmp").join(format!("rdy-{}", rdy_store::pio::own_uid()))
    );
    assert_eq!(mode(&in_tmp), 0o700);

    // a link or a file at the directory's name is refused, never followed
    let link_to = runtime.path().join("elsewhere");
    fs::create_dir(&link_to).unwrap();
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(&link_to, other.path().join("rdy")).unwrap();
    let e = lock_dir_in(Some(other.path())).unwrap_err().to_string();
    // the refusal names the directory, XDG_RUNTIME_DIR and what to do
    assert!(
        e.contains(&other.path().join("rdy").display().to_string()),
        "{e}"
    );
    assert!(e.contains("XDG_RUNTIME_DIR"), "{e}");
    assert!(e.contains("unset it"), "{e}");
    // a runtime directory that is not there (a container, an `su` without a login): the same
    let gone = runtime.path().join("gone").join("deeper");
    let e = lock_dir_in(Some(&gone)).unwrap_err().to_string();
    assert!(e.contains(&gone.join("rdy").display().to_string()), "{e}");
    assert!(
        e.contains("XDG_RUNTIME_DIR") && e.contains("unset it"),
        "{e}"
    );
}

/// An init takes the root lock before it makes its root: the root it names then is the one it has
/// once made, also under a link.
#[test]
fn canonical_root_of_a_root_not_made_yet_is_the_one_it_has_once_made() {
    let d = tempfile::tempdir().unwrap();
    let real = d.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let later = link.join("a").join("b");
    let before = canonical_root(&later);
    assert!(
        before.starts_with(fs::canonicalize(&real).unwrap()),
        "{before:?}"
    );
    fs::create_dir_all(&later).unwrap();
    assert_eq!(before, canonical_root(&later));
}

#[test]
fn root_lock_dir_is_private_to_the_user() {
    use std::os::unix::fs::PermissionsExt;
    let (_d, root) = lock_root();
    let path = lock_path(&root).unwrap();
    let dir = path.parent().unwrap();
    let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "{}", dir.display());
}

#[test]
fn ensure_private_dir_refuses_a_link_and_a_foreign_dir() {
    let d = tempfile::tempdir().unwrap();
    let real = d.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let me = rdy_store::pio::own_uid();
    assert!(matches!(
        ensure_private_dir_as(&link, me),
        Err(PrivateDirError::NotPrivate)
    ));
    assert!(matches!(
        ensure_private_dir_as(&real, me + 1),
        Err(PrivateDirError::NotPrivate)
    ));
    ensure_private_dir_as(&real, me).unwrap();
}
