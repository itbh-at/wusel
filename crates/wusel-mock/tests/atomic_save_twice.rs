// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Two saves in a row, the second while the first is still uploading. Each goes
//! through its own temporary, so to the engine these are two different files that
//! take the same name one after the other — and the second one's upload may only
//! assert what it replaces once the first one has landed and has a version.
//! Asserting the version from before both would turn our own first save into a
//! conflict with the second.
//!
//! Own test binary: it sets the process-global mock PUT delay.

mod common;

use wusel_core::state::ROOT_INODE;

/// `(name, content)` of everything on the server, sorted by name.
fn on_server(fixture: &std::path::Path) -> Vec<(String, String)> {
    let mut all: Vec<_> = std::fs::read_dir(fixture)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let content = std::fs::read(e.path()).unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                String::from_utf8(content).unwrap(),
            )
        })
        .collect();
    all.sort();
    all
}

#[test]
fn a_second_save_during_the_first_ones_upload_is_no_conflict() {
    let base = std::env::temp_dir().join(format!("wusel-mock-twosaves-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("doc.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    engine.lookup(ROOT_INODE, "doc.txt").expect("known");
    std::env::set_var("WUSEL_MOCK_PUT_DELAY_MS", "700");
    let save = |target: &str, tmp: &str, content: &[u8]| {
        let node = engine.create(ROOT_INODE, tmp).expect("create");
        engine.write(node.inode, 0, content).expect("write");
        engine.flush(node.inode).expect("flush");
        let start = std::time::Instant::now();
        engine
            .rename(ROOT_INODE, tmp, ROOT_INODE, target)
            .expect("rename onto the document");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "saving must not wait for the previous save's upload"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    save("doc.txt", ".goutputstream-1", b"first save");
    save("doc.txt", ".goutputstream-2", b"second save");
    save("doc.txt", ".goutputstream-3", b"third save");
    engine.wait_for_uploads();
    assert_eq!(
        on_server(&fixture),
        [("doc.txt".to_string(), "third save".to_string())]
    );

    // The same for a document that did not exist before the first save.
    save("new.txt", ".goutputstream-4", b"first save");
    save("new.txt", ".goutputstream-5", b"second save");
    engine.wait_for_uploads();
    std::env::remove_var("WUSEL_MOCK_PUT_DELAY_MS");
    assert_eq!(
        on_server(&fixture),
        [
            ("doc.txt".to_string(), "third save".to_string()),
            ("new.txt".to_string(), "second save".to_string())
        ]
    );

    std::fs::remove_dir_all(&base).ok();
}
