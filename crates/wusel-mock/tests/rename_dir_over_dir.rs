// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! `rename(2)` may put a directory in the place of an *empty* one, and only of an
//! empty one. The kernel leaves that check to the filesystem, and only the server
//! knows whether the directory is empty now — a `MOVE` that may overwrite deletes
//! it with everything in it.

mod common;

use wusel_core::state::ROOT_INODE;

use wusel_fsm::{Failure, Outcome};

#[test]
fn a_directory_replaces_an_empty_directory_but_not_a_full_one() {
    let base = std::env::temp_dir().join(format!("wusel-mock-dirdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    for dir in ["src", "empty", "full"] {
        std::fs::create_dir(fixture.join(dir)).unwrap();
    }
    std::fs::write(fixture.join("src/a.txt"), b"a").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    for dir in ["src", "empty", "full"] {
        engine.lookup(ROOT_INODE, dir).expect("known");
    }
    // It was empty when we listed it.
    let full = engine.lookup(ROOT_INODE, "full").unwrap();
    assert!(engine.list(full.inode).is_empty());
    std::fs::write(fixture.join("full/theirs.txt"), b"theirs").unwrap();

    let renamed = engine.rename(ROOT_INODE, "src", ROOT_INODE, "full");
    assert!(
        fixture.join("full/theirs.txt").exists(),
        "a directory was deleted with a file in it"
    );
    assert_eq!(renamed, Err(Outcome::Failed(Failure::Exists)));

    engine
        .rename(ROOT_INODE, "src", ROOT_INODE, "empty")
        .expect("over an empty directory");
    assert!(fixture.join("empty/a.txt").exists());
    assert!(!fixture.join("src").exists());

    std::fs::remove_dir_all(&base).ok();
}
