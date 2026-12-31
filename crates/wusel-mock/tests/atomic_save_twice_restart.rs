// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Two quick saves through a temporary file, and the session ends while the second
//! one is still uploading.
//!
//! The second save rests on the version the first one landed as. That has to
//! outlive the session, or the resumed upload collides with our own first save and
//! the newest content ends up in a conflicted copy.

mod common;

use std::time::Duration;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_restart_during_the_second_save_makes_no_copy() {
    let base = std::env::temp_dir().join(format!("wusel-mock-twice2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("doc.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "1");
    std::env::set_var("WUSEL_MOCK_PUT_DELAY_MS", "1500");

    let mock = common::Mock::serve(&fixture);
    let addr = mock.addr.clone();
    let engine = common::Engine::start(&addr);
    engine.lookup(ROOT_INODE, "doc.txt").expect("known");
    for content in [b"save 1", b"save 2"] {
        let tmp = engine
            .create(ROOT_INODE, ".goutputstream-1")
            .expect("create");
        engine.write(tmp.inode, 0, content).expect("write");
        engine.flush(tmp.inode).expect("flush");
        engine
            .rename(ROOT_INODE, ".goutputstream-1", ROOT_INODE, "doc.txt")
            .expect("rename onto the document");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::fs::read(fixture.join("doc.txt")).unwrap() != b"save 1" {
        assert!(std::time::Instant::now() < deadline, "save 1 never landed");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Well inside the second upload.
    std::thread::sleep(Duration::from_millis(700));
    drop(mock);
    drop(engine);
    std::env::remove_var("WUSEL_MOCK_PUT_DELAY_MS");
    assert_eq!(
        std::fs::read(fixture.join("doc.txt")).unwrap(),
        b"save 1",
        "the second save must not have landed yet"
    );

    let _mock = common::Mock::serve_on(&fixture, &addr);
    let engine = common::Engine::start(&addr);
    engine.wait_for_uploads();
    assert_eq!(std::fs::read(fixture.join("doc.txt")).unwrap(), b"save 2");
    assert_eq!(
        std::fs::read_dir(&fixture).unwrap().count(),
        1,
        "a conflicted copy of our own save"
    );

    std::fs::remove_dir_all(&base).ok();
}
