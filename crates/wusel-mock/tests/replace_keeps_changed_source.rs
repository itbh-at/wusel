// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! `mv a b` over an existing `b`: `b` gets the content of `a` we know, and `a` is
//! then removed from the server. If somebody saved a new version of `a` in the
//! meantime, that version is in neither place yet — so it must not be removed.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_source_that_changed_on_the_server_is_not_removed() {
    let base = std::env::temp_dir().join(format!("wusel-mock-srcchg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("a.txt"), b"version 1 of a").unwrap();
    std::fs::write(fixture.join("b.txt"), b"b").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    let a = engine.lookup(ROOT_INODE, "a.txt").expect("known");
    engine.lookup(ROOT_INODE, "b.txt").expect("known");
    // Open for writing and close again: our copy of version 1 is on disk now.
    engine.write(a.inode, 0, b"V").expect("write");
    engine.flush(a.inode).expect("flush");
    engine.wait_for_uploads();

    std::fs::write(fixture.join("a.txt"), b"their version 2 of a").unwrap();
    engine
        .rename(ROOT_INODE, "a.txt", ROOT_INODE, "b.txt")
        .expect("rename");

    let everywhere: Vec<String> = std::fs::read_dir(&fixture)
        .unwrap()
        .map(|e| String::from_utf8(std::fs::read(e.unwrap().path()).unwrap()).unwrap())
        .collect();
    assert!(
        everywhere.iter().any(|c| c == "their version 2 of a"),
        "their version is gone: {everywhere:?}"
    );

    std::fs::remove_dir_all(&base).ok();
}
