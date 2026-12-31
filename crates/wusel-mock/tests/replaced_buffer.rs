// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! End-to-end: a file replaced by a rename takes its write buffer with it.
//!
//! `mv b.txt a.txt` removes the old `a.txt`, including an edit of it that was
//! parked. SQLite may hand its number to the next new file. With the buffer still
//! open under that number, the new file would read as the dead edit, and closing
//! it would upload the dead edit over whatever the server has.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_replaced_files_buffer_never_reaches_another_file() {
    let base = std::env::temp_dir().join(format!("wusel-mock-replaced-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("b.txt"), b"bbb").unwrap();

    common::xdg_sandbox(&base);
    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);

    engine.resolve("b.txt").unwrap().unwrap();
    // A new file whose upload is refused for good, so its bytes stay parked.
    let parked = engine.create(ROOT_INODE, "a.fail-perm").unwrap();
    engine.write(parked.inode, 0, b"parked bytes").unwrap();
    engine.flush(parked.inode).unwrap();
    engine.wait_for_uploads();
    let buffer = wusel_core::config::Account::new("default")
        .cache_dir()
        .join("scratch")
        .join(parked.inode.to_string());
    assert!(buffer.exists());

    engine
        .rename(ROOT_INODE, "b.txt", ROOT_INODE, "a.fail-perm")
        .unwrap();
    engine.wait_for_uploads();
    assert!(!buffer.exists(), "replaced means gone, buffer included");

    // A colleague's new file shows up.
    std::fs::write(fixture.join("important.txt"), b"colleague's work").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let important = loop {
        if let Some(n) = engine.lookup(ROOT_INODE, "important.txt") {
            break n;
        }
        assert!(std::time::Instant::now() < deadline, "never listed");
        engine.sync_trigger()();
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(
        engine.read(important.inode, 0, 64).unwrap(),
        b"colleague's work"
    );
    engine.flush(important.inode).unwrap(); // closed without a change
    engine.wait_for_uploads();
    assert_eq!(
        std::fs::read(fixture.join("important.txt")).unwrap(),
        b"colleague's work"
    );

    std::fs::remove_dir_all(&base).ok();
}
