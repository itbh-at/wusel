// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Saving through a temporary file that never reaches the server — GNOME's
//! `.goutputstream-XXXXXX` and every other ignored name. Renamed over the
//! document, its content is uploaded as the document's next version, and that
//! upload has to assert the version it replaces.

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
fn a_save_through_a_local_temporary_does_not_overwrite_a_newer_version() {
    let base = std::env::temp_dir().join(format!("wusel-mock-gsave-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("shared.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    engine.lookup(ROOT_INODE, "shared.txt").expect("known");
    let tmp = engine
        .create(ROOT_INODE, ".goutputstream-AbCdEf")
        .expect("create");
    engine.write(tmp.inode, 0, b"my edit").expect("write");
    engine.flush(tmp.inode).expect("flush");

    std::fs::write(fixture.join("shared.txt"), b"their version 2").unwrap();
    engine
        .rename(
            ROOT_INODE,
            ".goutputstream-AbCdEf",
            ROOT_INODE,
            "shared.txt",
        )
        .expect("rename onto the document");
    engine.wait_for_uploads();

    let files = on_server(&fixture);
    assert!(
        files.contains(&("shared.txt".into(), "their version 2".into())),
        "their version was overwritten: {files:?}"
    );
    assert!(
        files
            .iter()
            .any(|(n, c)| n.contains("conflicted copy") && c == "my edit"),
        "our version was lost: {files:?}"
    );

    std::fs::remove_dir_all(&base).ok();
}
