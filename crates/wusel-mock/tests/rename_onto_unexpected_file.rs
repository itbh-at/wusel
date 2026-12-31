// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Renaming to a name that is free as far as we know, while somebody else has
//! created a file there. The rename must fail, not delete their file.

mod common;

use wusel_core::state::ROOT_INODE;

use wusel_fsm::{Failure, Outcome};

#[test]
fn a_rename_does_not_replace_a_file_we_did_not_know_of() {
    let base = std::env::temp_dir().join(format!("wusel-mock-unexpected-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("mine.txt"), b"mine").unwrap();
    std::fs::create_dir(fixture.join("mine")).unwrap();
    std::fs::write(fixture.join("mine/inner.txt"), b"mine").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    engine.lookup(ROOT_INODE, "mine.txt").expect("known");
    assert!(engine.lookup(ROOT_INODE, "theirs.txt").is_none());

    std::fs::write(fixture.join("theirs.txt"), b"theirs").unwrap();
    let renamed = engine.rename(ROOT_INODE, "mine.txt", ROOT_INODE, "theirs.txt");
    assert_eq!(
        std::fs::read(fixture.join("theirs.txt")).unwrap(),
        b"theirs",
        "their file was deleted by our rename"
    );
    assert_eq!(std::fs::read(fixture.join("mine.txt")).unwrap(), b"mine");
    assert_eq!(renamed, Err(Outcome::Failed(Failure::Exists)));

    // A directory likewise.
    std::fs::create_dir(fixture.join("theirs")).unwrap();
    std::fs::write(fixture.join("theirs/inner.txt"), b"theirs").unwrap();
    let renamed = engine.rename(ROOT_INODE, "mine", ROOT_INODE, "theirs");
    assert_eq!(
        std::fs::read(fixture.join("theirs/inner.txt")).unwrap(),
        b"theirs",
        "their directory was deleted by our rename"
    );
    assert!(fixture.join("mine/inner.txt").exists());
    assert_eq!(renamed, Err(Outcome::Failed(Failure::Exists)));

    // What was in the way becomes visible, so the user can see why.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while engine.lookup(ROOT_INODE, "theirs.txt").is_none() {
        assert!(std::time::Instant::now() < deadline, "never listed");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // And to a name that is really free, a rename still works.
    engine
        .rename(ROOT_INODE, "mine.txt", ROOT_INODE, "free.txt")
        .expect("rename to a free name");
    assert_eq!(std::fs::read(fixture.join("free.txt")).unwrap(), b"mine");
    assert!(!fixture.join("mine.txt").exists());

    std::fs::remove_dir_all(&base).ok();
}
