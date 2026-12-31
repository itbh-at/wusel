// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! An editor may save by renaming the document to a backup, writing a new one
//! and deleting the backup (vim). If somebody else saved in the meantime, the
//! backup holds their version, and the editor has no idea: deleting it is
//! refused, although the listing after the upload has named that version.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_backup_that_holds_somebody_elses_version_is_not_deleted() {
    let base = std::env::temp_dir().join(format!("wusel-mock-delbackup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    for dir in ["ordinary", "again", "read", "past-end"] {
        std::fs::create_dir_all(fixture.join(dir)).unwrap();
        std::fs::write(fixture.join(dir).join("doc.txt"), b"version 1").unwrap();
    }
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);
    let open = |name: &str| {
        let dir = engine.lookup(ROOT_INODE, name).expect("folder").inode;
        let doc = engine.lookup(dir, "doc.txt").expect("document").inode;
        assert_eq!(engine.read(doc, 0, 64).unwrap(), b"version 1");
        dir
    };
    let save = |dir: u64| {
        engine.rename(dir, "doc.txt", dir, "doc.txt~").unwrap();
        let new = engine.create(dir, "doc.txt").expect("create").inode;
        engine.write(new, 0, b"my edit of version 1").unwrap();
        engine.flush(new).unwrap();
        engine.wait_for_uploads();
    };
    let theirs = |name: &str| fixture.join(name).join("doc.txt");
    let backup = |name: &str| std::fs::read(fixture.join(name).join("doc.txt~")).ok();

    // Nobody else saved: the backup goes at the first attempt.
    let dir = open("ordinary");
    save(dir);
    engine.remove(dir, "doc.txt~").expect("our own backup");
    assert_eq!(backup("ordinary"), None);

    // Somebody did. The refusal is the notice; the next delete means it.
    let dir = open("again");
    std::fs::write(theirs("again"), b"their version 2").unwrap();
    save(dir);
    let refused = engine.remove(dir, "doc.txt~");
    assert_eq!(
        backup("again").as_deref(),
        Some(&b"their version 2"[..]),
        "their version was deleted with the backup"
    );
    assert!(refused.is_err(), "the refusal must be reported");
    engine.remove(dir, "doc.txt~").expect("asked for again");
    assert_eq!(backup("again"), None);

    // Reading it is as good as a refusal.
    let dir = open("read");
    std::fs::write(theirs("read"), b"their version 2").unwrap();
    save(dir);
    let node = engine.lookup(dir, "doc.txt~").expect("backup").inode;
    assert_eq!(engine.read(node, 0, 64).unwrap(), b"their version 2");
    engine.remove(dir, "doc.txt~").expect("it has been read");
    assert_eq!(backup("read"), None);

    // But not an answer without any of its bytes.
    let dir = open("past-end");
    std::fs::write(theirs("past-end"), b"their version 2").unwrap();
    save(dir);
    let node = engine.lookup(dir, "doc.txt~").expect("backup");
    assert_eq!(engine.read(node.inode, node.size, 64).unwrap(), b"");
    let refused = engine.remove(dir, "doc.txt~");
    assert_eq!(
        backup("past-end").as_deref(),
        Some(&b"their version 2"[..]),
        "a read past the end counted as having read their version"
    );
    assert!(refused.is_err(), "the refusal must be reported");

    std::fs::remove_dir_all(&base).ok();
}
