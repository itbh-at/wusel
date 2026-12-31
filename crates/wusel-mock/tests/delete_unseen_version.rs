// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A delete is meant for the file as it is known here. A newer version that
//! somebody saved in the meantime is not deleted unseen: the delete is refused,
//! the folder is listed again, and only then can that version be deleted.
//!
//! What is known here must not get in the way: a version of our own, one the
//! server did not name, and a folder are deleted at the first attempt.

mod common;

use std::time::{Duration, Instant};

use wusel_core::state::ROOT_INODE;

#[test]
fn a_version_nobody_here_has_seen_is_not_deleted() {
    let base = std::env::temp_dir().join(format!("wusel-mock-delunseen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(fixture.join("folder")).unwrap();
    std::fs::write(fixture.join("folder/inner.txt"), b"inner").unwrap();
    for name in ["theirs.txt", "ours.txt", "ours.no-etag.txt"] {
        std::fs::write(fixture.join(name), b"version 1").unwrap();
    }
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);
    let known = engine.lookup(ROOT_INODE, "theirs.txt").expect("known");

    // Somebody else saves, then `rm` here.
    let theirs = fixture.join("theirs.txt");
    std::fs::write(&theirs, b"their version 2").unwrap();
    let refused = engine.remove(ROOT_INODE, "theirs.txt");
    assert_eq!(
        std::fs::read(&theirs).ok().as_deref(),
        Some(&b"their version 2"[..]),
        "a version nobody here has seen was deleted"
    );
    assert!(refused.is_err(), "the refusal must be reported");

    // The refusal has the folder listed again, without anybody asking for it.
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.stat(known.inode).expect("still there").etag == known.etag {
        assert!(Instant::now() < deadline, "the folder was not listed again");
        std::thread::sleep(Duration::from_millis(20));
    }
    engine
        .remove(ROOT_INODE, "theirs.txt")
        .expect("now that version is known");
    assert!(!theirs.exists());

    // Our own save has just landed; its version is the one to delete. Without
    // an ETag in the answer there is no version to name.
    for name in ["ours.txt", "ours.no-etag.txt"] {
        let node = engine.lookup(ROOT_INODE, name).expect(name).inode;
        engine.truncate(node, 0).unwrap();
        engine.write(node, 0, b"our version 2, saved").unwrap();
        engine.flush(node).unwrap();
        engine.remove(ROOT_INODE, name).expect(name);
        assert!(!fixture.join(name).exists(), "{name} is still there");
    }

    // A folder's ETag changes with everything below it, so it is not asked for.
    let folder = engine.lookup(ROOT_INODE, "folder").expect("folder");
    engine.list(folder.inode);
    std::fs::write(fixture.join("folder/inner.txt"), b"inner, changed").unwrap();
    engine.remove(ROOT_INODE, "folder").expect("folder");
    assert!(!fixture.join("folder").exists());

    std::fs::remove_dir_all(&base).ok();
}
