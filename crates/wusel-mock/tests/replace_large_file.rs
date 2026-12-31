// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A save through an uploaded temporary that is too large for one `PUT`: the
//! document is updated in chunks, and a newer version of it is kept all the same.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_large_save_updates_the_document_or_keeps_both() {
    let base = std::env::temp_dir().join(format!("wusel-mock-replbig-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("big.bin"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    engine.lookup(ROOT_INODE, "big.bin").expect("known");
    let save = |fill: u8| {
        let content = vec![fill; wusel_core::webdav::CHUNK_SIZE as usize + 1000];
        let tmp = engine.create(ROOT_INODE, "big.bin.AbCdEf").expect("create");
        engine.write(tmp.inode, 0, &content).expect("write");
        engine.flush(tmp.inode).expect("flush");
        engine.wait_for_uploads();
        content
    };
    let rename = || {
        engine
            .rename(ROOT_INODE, "big.bin.AbCdEf", ROOT_INODE, "big.bin")
            .expect("rename onto the document");
        engine.wait_for_uploads();
        assert!(!fixture.join("big.bin.AbCdEf").exists());
    };

    let first = save(b'a');
    rename();
    assert!(std::fs::read(fixture.join("big.bin")).unwrap() == first);
    assert_eq!(std::fs::read_dir(&fixture).unwrap().count(), 1);

    let second = save(b'b');
    std::fs::write(fixture.join("big.bin"), b"their version").unwrap();
    rename();
    // Not `assert_eq!`: a failure would print the megabytes.
    assert!(
        std::fs::read(fixture.join("big.bin")).unwrap() == b"their version",
        "their version was overwritten"
    );
    let copy = std::fs::read_dir(&fixture)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains("conflicted copy"))
        .expect("ours is parked as a conflicted copy");
    assert!(std::fs::read(copy).unwrap() == second);

    std::fs::remove_dir_all(&base).ok();
}
