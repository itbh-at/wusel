// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A directory that is empty on the server can still hold files here that never
//! got there: refused, ignored by name, or not uploaded yet. Their only copy goes
//! with the directory, so `rename(2)` has to find it as full as the user does.

mod common;

use wusel_core::state::ROOT_INODE;
use wusel_fsm::{Failure, Outcome};

#[test]
fn a_directory_with_local_files_is_not_replaced() {
    let base = std::env::temp_dir().join(format!("wusel-mock-dirlocal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    for dir in [
        "src",
        "refused",
        "unsent",
        "ignored",
        "nested/sub",
        "edited",
    ] {
        std::fs::create_dir_all(fixture.join(dir)).unwrap();
    }
    std::fs::write(fixture.join("src/a.txt"), b"a").unwrap();
    std::fs::write(fixture.join("edited/f.txt"), b"theirs").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    engine.lookup(ROOT_INODE, "src").expect("known");
    for (dir, name) in [
        ("refused", "only.fail-perm"),
        ("unsent", "open.txt"),
        ("ignored", ".~lock.doc.odt#"),
        ("nested", "deep.txt"),
    ] {
        let target = engine.lookup(ROOT_INODE, dir).expect("known").inode;
        let holder = if dir == "nested" {
            // Its parent is gone from the server, but not from here yet.
            let sub = engine.lookup(target, "sub").expect("known").inode;
            assert!(engine.list(sub).is_empty());
            std::fs::remove_dir(fixture.join("nested/sub")).unwrap();
            sub
        } else {
            assert!(engine.list(target).is_empty());
            target
        };
        let file = engine.create(holder, name).expect("create");
        engine.write(file.inode, 0, b"only copy").expect("write");
        if dir == "refused" || dir == "ignored" {
            engine.flush(file.inode).expect("flush");
            engine.wait_for_uploads();
        }

        assert_eq!(
            engine.rename(ROOT_INODE, "src", ROOT_INODE, dir),
            Err(Outcome::Failed(Failure::Exists)),
            "{dir}"
        );
        assert_eq!(engine.read(file.inode, 0, 64).unwrap(), b"only copy");
        assert!(fixture.join("src/a.txt").exists());
    }

    // The same for an edit of a file that has since been deleted on the server.
    let edited = engine.lookup(ROOT_INODE, "edited").expect("known").inode;
    let file = engine.lookup(edited, "f.txt").expect("known");
    engine.write(file.inode, 0, b"only copy").expect("write");
    std::fs::remove_file(fixture.join("edited/f.txt")).unwrap();
    assert_eq!(
        engine.rename(ROOT_INODE, "src", ROOT_INODE, "edited"),
        Err(Outcome::Failed(Failure::Exists))
    );
    assert_eq!(engine.read(file.inode, 0, 64).unwrap(), b"only copy");

    std::fs::remove_dir_all(&base).ok();
}
