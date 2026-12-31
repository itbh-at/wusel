// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A server that does not name the version an upload created, and a listing that
//! does while the next edit is open.
//!
//! That edit started from a file on the server at an unknown version, which is not
//! the same as a file created here: it must not claim that the name is free, or an
//! ordinary save becomes a conflicted copy of the user's own file.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_version_listed_during_an_edit_does_not_make_it_a_conflict() {
    let base = std::env::temp_dir().join(format!("wusel-mock-noetag2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("doc.no-etag.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);
    let doc = engine.lookup(ROOT_INODE, "doc.no-etag.txt").expect("known");
    let edit = |engine: &common::Engine, content: &[u8]| {
        engine.truncate(doc.inode, 0).expect("truncate");
        engine.write(doc.inode, 0, content).expect("write");
    };
    edit(&engine, b"save 1");
    engine.flush(doc.inode).expect("flush");
    engine.wait_for_uploads();
    assert_eq!(engine.stat(doc.inode).unwrap().etag, "", "version unknown");

    edit(&engine, b"save 2");
    engine.wait_until_stale("doc.no-etag.txt", "");
    engine.flush(doc.inode).expect("flush");
    engine.wait_for_uploads();
    assert_eq!(
        std::fs::read(fixture.join("doc.no-etag.txt")).unwrap(),
        b"save 2"
    );
    assert_eq!(
        std::fs::read_dir(&fixture).unwrap().count(),
        1,
        "a conflicted copy of our own file"
    );

    std::fs::remove_dir_all(&base).ok();
}
