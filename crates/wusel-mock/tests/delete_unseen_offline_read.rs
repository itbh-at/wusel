// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A backup that holds somebody else's version (see `delete_unseen_backup.rs`)
//! is read while the server is away. The answer is the outdated local copy, so
//! nobody has seen their version, and deleting the backup is still refused.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn an_outdated_copy_does_not_count_as_having_read_the_newer_version() {
    let base = std::env::temp_dir().join(format!("wusel-mock-deloffline-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("doc.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let addr = mock.addr.clone();
    let engine = common::Engine::start(&addr);

    // Reading the whole document leaves a local copy of it.
    let doc = engine.lookup(ROOT_INODE, "doc.txt").expect("document");
    assert_eq!(engine.read(doc.inode, 0, 64).unwrap(), b"version 1");

    std::fs::write(fixture.join("doc.txt"), b"their version 2").unwrap();
    engine
        .rename(ROOT_INODE, "doc.txt", ROOT_INODE, "doc.txt~")
        .unwrap();
    let new = engine.create(ROOT_INODE, "doc.txt").expect("create").inode;
    engine.write(new, 0, b"my edit of version 1").unwrap();
    engine.flush(new).unwrap();
    engine.wait_for_uploads();
    let backup = engine.lookup(ROOT_INODE, "doc.txt~").expect("backup");
    assert_ne!(backup.etag, doc.etag, "their version has been listed");
    assert_eq!(backup.file_id, doc.file_id, "a rename keeps the file id");

    drop(mock);
    assert_eq!(
        engine.read(backup.inode, 0, 64).expect("the local copy"),
        b"version 1"
    );
    let _mock = common::Mock::serve_on(&fixture, &addr);

    let refused = engine.remove(ROOT_INODE, "doc.txt~");
    assert_eq!(
        std::fs::read(fixture.join("doc.txt~")).ok().as_deref(),
        Some(&b"their version 2"[..]),
        "their version was deleted, and only the old one had been read"
    );
    assert!(refused.is_err(), "the refusal must be reported");
    engine
        .remove(ROOT_INODE, "doc.txt~")
        .expect("asked for again");
    assert!(!fixture.join("doc.txt~").exists());

    std::fs::remove_dir_all(&base).ok();
}
