// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Somebody else saves a file while our chunked upload of it is running. Both
//! versions must survive: theirs under the name, ours as a conflicted copy.
//!
//! The mock's `.raced-save.` marker saves their version right before the final
//! `MOVE` is evaluated.

mod common;

use wusel_core::state::ROOT_INODE;
use wusel_mock::RACED_BYTE;

#[test]
fn a_version_saved_during_a_chunked_upload_leads_to_a_conflicted_copy() {
    let base = std::env::temp_dir().join(format!("wusel-mock-chunkconf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    common::xdg_sandbox(&base);
    let name = "big.raced-save.bin";
    std::fs::write(fixture.join(name), b"version 1").unwrap();

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);
    let node = engine.lookup(ROOT_INODE, name).expect("listed");
    assert_eq!(engine.read(node.inode, 0, 64).unwrap(), b"version 1");

    let data: Vec<u8> = (0..6 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    engine.write(node.inode, 0, &data).expect("write");
    engine.flush(node.inode).expect("flush");
    engine.wait_for_uploads();

    let theirs = std::fs::read(fixture.join(name)).unwrap();
    assert!(
        theirs.iter().all(|b| *b == RACED_BYTE),
        "their version was overwritten"
    );
    let copies: Vec<_> = std::fs::read_dir(&fixture)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("conflicted copy"))
        .collect();
    assert_eq!(copies.len(), 1, "one conflicted copy: {copies:?}");
    assert!(
        std::fs::read(copies[0].path()).unwrap() == data,
        "the copy holds our edit"
    );
    assert!(
        engine.upload_state(node.inode).is_none(),
        "nothing is owed any more"
    );
    assert_eq!(
        common::staged_uploads(&mock.addr),
        0,
        "the refused upload's chunks are gone"
    );

    std::fs::remove_dir_all(&base).ok();
}
