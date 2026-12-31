// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! `mv a b` over an existing `b` right after a start, while `a` still has an edit
//! from the last session that is not on the server. Nothing has reopened it yet,
//! but it is on record as owed, so it is what `b` gets — it must not be dropped
//! in favour of the older content on the server.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn an_edit_owed_since_the_last_session_is_not_dropped() {
    let base = std::env::temp_dir().join(format!("wusel-mock-owededit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("a.fail-perm"), b"version 1").unwrap();
    std::fs::write(fixture.join("b.txt"), b"b").unwrap();
    common::xdg_sandbox(&base);
    let mock = common::Mock::serve(&fixture);

    let engine = common::Engine::start(&mock.addr);
    let a = engine.lookup(ROOT_INODE, "a.fail-perm").expect("known");
    engine.lookup(ROOT_INODE, "b.txt").expect("known");
    engine.write(a.inode, 0, b"Edited!").expect("write");
    engine.flush(a.inode).expect("flush");
    engine.wait_for_uploads(); // refused for good, so no retry reopens it
    drop(engine);

    let engine = common::Engine::start(&mock.addr);
    engine
        .rename(ROOT_INODE, "a.fail-perm", ROOT_INODE, "b.txt")
        .expect("rename");
    assert_eq!(
        std::fs::read_to_string(fixture.join("b.txt")).unwrap(),
        "Edited! 1"
    );

    std::fs::remove_dir_all(&base).ok();
}
