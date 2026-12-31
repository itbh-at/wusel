// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A delete whose answer is lost is sent again and finds nothing left to delete.
//! That is what was asked for, not a failure — and not a newer version either,
//! although the server answers a missing file with 412 when a version is named.
//!
//! The lost answer to an upload is the other way round: the server then has a
//! version of ours we do not know of. Refusing to delete it is the safe side,
//! and nothing of the edit may be dropped with the refusal.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_delete_whose_answer_is_lost_succeeds() {
    let base = std::env::temp_dir().join(format!("wusel-mock-dellost-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(fixture.join("folder.lost-delete")).unwrap();
    for name in ["doc.lost-delete.txt", "gone.txt", "saved.lost-once.txt"] {
        std::fs::write(fixture.join(name), b"version 1").unwrap();
    }
    common::xdg_sandbox(&base);
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "99999");

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);
    engine.list(ROOT_INODE);

    // Deleted by somebody else already.
    std::fs::remove_file(fixture.join("gone.txt")).unwrap();
    for name in ["doc.lost-delete.txt", "folder.lost-delete", "gone.txt"] {
        assert_eq!(engine.remove(ROOT_INODE, name), Ok(()), "{name}");
        assert!(!fixture.join(name).exists(), "{name}");
        assert!(engine.lookup(ROOT_INODE, name).is_none(), "{name}");
    }

    // Our save landed, but we do not know it.
    let name = "saved.lost-once.txt";
    let doc = engine.lookup(ROOT_INODE, name).expect(name).inode;
    engine.truncate(doc, 0).unwrap();
    engine.write(doc, 0, b"our version 2").unwrap();
    engine.flush(doc).unwrap();
    engine.wait_until_upload_attempted(doc);
    assert!(engine.remove(ROOT_INODE, name).is_err());
    assert_eq!(engine.read(doc, 0, 64).unwrap(), b"our version 2");
    // The next attempt to save settles what the server has, and then it goes.
    engine.flush(doc).unwrap();
    engine.wait_for_uploads();
    engine.remove(ROOT_INODE, name).expect(name);
    assert!(!fixture.join(name).exists());

    std::fs::remove_dir_all(&base).ok();
}
