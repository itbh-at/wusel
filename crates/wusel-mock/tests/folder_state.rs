// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! An unpinned folder's own emblem, folded from what is known below it.
//!
//! A folder has no content of its own, so its file-manager emblem has to say
//! something about its subtree: nothing here, some of it here, all of it here.
//! The fold reads only the local database and cache — so "known" is the word
//! that matters, and a folder never listed is online-only by definition.

mod common;

use wusel_core::config::Account;
use wusel_core::provider::{FileState, FolderState, Invalidation};
use wusel_core::state::ROOT_INODE;

/// Read a file whole and wait for the background fill to land in the cache.
fn hydrate(engine: &common::Engine, ino: u64) {
    engine.read(ino, 0, 64).unwrap();
    for _ in 0..100 {
        if engine.state(ino) == Some(FileState::Cached) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("inode {ino} never became cached");
}

#[test]
fn a_folder_reports_what_is_here_below_it() {
    let base = std::env::temp_dir().join(format!("wusel-mock-folder-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(fixture.join("a/sub")).unwrap();
    std::fs::create_dir_all(fixture.join("empty")).unwrap();
    std::fs::create_dir_all(fixture.join("never")).unwrap();
    std::fs::create_dir_all(fixture.join("work.relist-fails")).unwrap();
    std::fs::create_dir_all(fixture.join("pp")).unwrap();
    std::fs::create_dir_all(fixture.join("lock")).unwrap();
    std::fs::create_dir_all(fixture.join("up")).unwrap();
    std::fs::write(fixture.join("a/x"), b"x").unwrap();
    std::fs::write(fixture.join("a/y"), b"y").unwrap();
    std::fs::write(fixture.join("a/sub/z"), b"z").unwrap();
    std::fs::write(fixture.join("never/w"), b"w").unwrap();
    std::fs::write(fixture.join("pp/k"), b"k").unwrap();
    std::fs::write(fixture.join("lock/doc"), b"doc").unwrap();
    std::fs::write(fixture.join("up/far"), b"far").unwrap();

    common::xdg_sandbox(&base);
    // Keep a refused upload parked rather than retried, so it stays pending.
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "99999");
    let mock = common::Mock::serve(&fixture);
    let addr = mock.addr.clone();
    let mut engine = common::Engine::start(&addr);
    let changes = engine.take_invalidations().expect("the change channel");

    // Never listed: its contents are unknown, so opening anything in it costs
    // the network. Resolving the folder lists its parent, not the folder.
    let never = engine.resolve("never").unwrap().expect("never");
    assert_eq!(
        engine.state(never.inode),
        None,
        "no content state of its own"
    );
    assert_eq!(
        engine.folder_state(never.inode),
        Some(FolderState::OnlineOnly)
    );

    // Listed, nothing read: still online-only.
    let a = engine.resolve("a").unwrap().expect("a");
    engine.list(a.inode);
    assert_eq!(engine.folder_state(a.inode), Some(FolderState::OnlineOnly));

    // One file here, the rest not: partial.
    let x = engine.resolve("a/x").unwrap().expect("a/x");
    let y = engine.resolve("a/y").unwrap().expect("a/y");
    hydrate(&engine, x.inode);
    hydrate(&engine, y.inode);
    // `sub` has not been listed: unknown below it counts as missing, even with
    // every direct file of `a` here.
    assert_eq!(engine.folder_state(a.inode), Some(FolderState::Partial));

    // `sub` listed but `z` unread: still partial, now because of a known file.
    let z = engine.resolve("a/sub/z").unwrap().expect("a/sub/z");
    assert_eq!(engine.folder_state(a.inode), Some(FolderState::Partial));
    let sub = engine.resolve("a/sub").unwrap().expect("a/sub");
    assert_eq!(
        engine.folder_state(sub.inode),
        Some(FolderState::OnlineOnly)
    );

    // Everything below read: cached.
    hydrate(&engine, z.inode);
    assert_eq!(engine.folder_state(sub.inode), Some(FolderState::Cached));
    assert_eq!(engine.folder_state(a.inode), Some(FolderState::Cached));

    // An empty, listed folder needs nothing from the network. Its first
    // listing has no child to announce, so the folder itself is announced:
    // the emblem drawn before it was opened said "online-only".
    let empty = engine.resolve("empty").unwrap().expect("empty");
    assert_eq!(
        engine.folder_state(empty.inode),
        Some(FolderState::OnlineOnly)
    );
    changes.try_iter().for_each(drop);
    engine.list(empty.inode);
    assert_eq!(engine.folder_state(empty.inode), Some(FolderState::Cached));
    assert!(
        changes.try_iter().any(|c| matches!(
            c,
            Invalidation::Entry { ref path, .. } if path == "empty"
        )),
        "the first listing announces the folder itself"
    );

    // A folder created here is empty by construction: cached without ever
    // being listed, and it leaves its parent's state alone.
    let fresh = engine.mkdir(empty.inode, "New Folder").unwrap();
    assert_eq!(engine.folder_state(fresh.inode), Some(FolderState::Cached));
    assert_eq!(engine.folder_state(empty.inode), Some(FolderState::Cached));

    // A create that finds the folder already on the server knows nothing of
    // its contents, so it stays online-only.
    let again = engine.mkdir(ROOT_INODE, "never").unwrap();
    assert_eq!(again.inode, never.inode);
    assert_eq!(
        engine.folder_state(never.inode),
        Some(FolderState::OnlineOnly)
    );

    // MKCOL succeeds but the parent relist fails. Another client adds a
    // file before we retry: the later listing cannot assume an empty folder.
    let work = engine.lookup(ROOT_INODE, "work.relist-fails").unwrap();
    assert!(engine.mkdir(work.inode, "new").is_err());
    std::fs::write(fixture.join("work.relist-fails/new/remote"), b"remote").unwrap();
    let new = engine.lookup(work.inode, "new").unwrap();
    assert_eq!(
        engine.folder_state(new.inode),
        Some(FolderState::OnlineOnly)
    );
    assert!(engine
        .list(new.inode)
        .iter()
        .any(|row| row.name == "remote"));

    // A pinned folder keeps reporting its pin, and no folded state.
    engine.pin("a").unwrap();
    assert_eq!(engine.state(a.inode), Some(FileState::Pinned));
    assert_eq!(engine.folder_state(a.inode), None);
    engine.unpin("a").unwrap();
    assert_eq!(engine.state(a.inode), None);
    assert_eq!(engine.folder_state(a.inode), Some(FolderState::Cached));

    // A pinned file whose bytes are gone (pinned-pending) inside an unpinned
    // folder counts as missing: the pin is a promise, not a copy.
    let pp = engine.resolve("pp").unwrap().expect("pp");
    let k = engine.resolve("pp/k").unwrap().expect("pp/k");
    engine.pin("pp/k").unwrap();
    assert_eq!(engine.folder_state(pp.inode), Some(FolderState::Cached));
    let blob = Account::new("default")
        .blob_cache_dir()
        .join(k.file_id.expect("the mock assigns file ids").to_string());
    std::fs::remove_file(&blob).unwrap();
    assert_eq!(engine.state(k.inode), Some(FileState::PinnedPending));
    assert_eq!(engine.folder_state(pp.inode), Some(FolderState::OnlineOnly));

    // A local-only, ignored file (a lock file) changes nothing.
    let lock = engine.resolve("lock").unwrap().expect("lock");
    let doc = engine.resolve("lock/doc").unwrap().expect("lock/doc");
    hydrate(&engine, doc.inode);
    assert_eq!(engine.folder_state(lock.inode), Some(FolderState::Cached));
    let lockfile = engine.create(lock.inode, ".~lock.doc#").unwrap();
    engine.write(lockfile.inode, 0, b"me").unwrap();
    engine.flush(lockfile.inode).unwrap();
    let row = engine.stat(lockfile.inode).expect("the lock file's row");
    assert_eq!(row.file_id, None, "flushed, and still local-only");
    assert_eq!(engine.upload_state(lockfile.inode), None, "never uploaded");
    assert_eq!(engine.folder_state(lock.inode), Some(FolderState::Cached));

    // A pending upload's bytes are here, server id or not.
    let up = engine.resolve("up").unwrap().expect("up");
    engine.list(up.inode);
    assert_eq!(engine.folder_state(up.inode), Some(FolderState::OnlineOnly));
    let new = engine.create(up.inode, "new.fail-perm").unwrap();
    engine.write(new.inode, 0, b"new").unwrap();
    engine.flush(new.inode).unwrap();
    engine.wait_for_uploads();
    assert!(engine.upload_state(new.inode).is_some(), "parked, not gone");
    assert_eq!(engine.folder_state(up.inode), Some(FolderState::Partial));

    // A file carries no folded state.
    assert_eq!(engine.folder_state(x.inode), None);

    std::fs::remove_dir_all(&base).ok();
}
