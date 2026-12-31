// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A document is deleted on the server while it is being edited here. Saving it
//! brings it back under its name: there is no other version to keep it apart from.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn saving_a_document_deleted_elsewhere_brings_it_back() {
    let base = std::env::temp_dir().join(format!("wusel-mock-savedel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    for name in ["temp.txt", "in-place.txt"] {
        std::fs::write(fixture.join(name), b"version 1").unwrap();
    }
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);
    engine.list(ROOT_INODE);

    let temp = engine
        .create(ROOT_INODE, ".goutputstream-1")
        .expect("create")
        .inode;
    engine.write(temp, 0, b"my edit").unwrap();
    engine.flush(temp).unwrap();
    std::fs::remove_file(fixture.join("temp.txt")).unwrap();
    engine
        .rename(ROOT_INODE, ".goutputstream-1", ROOT_INODE, "temp.txt")
        .expect("rename over the document");

    let doc = engine.lookup(ROOT_INODE, "in-place.txt").unwrap().inode;
    engine.truncate(doc, 0).unwrap();
    engine.write(doc, 0, b"my edit").unwrap();
    std::fs::remove_file(fixture.join("in-place.txt")).unwrap();
    engine.flush(doc).unwrap();
    engine.wait_for_uploads();

    let mut left: Vec<_> = std::fs::read_dir(&fixture)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["in-place.txt", "temp.txt"]);
    for name in left {
        assert_eq!(std::fs::read(fixture.join(&name)).unwrap(), b"my edit");
    }

    std::fs::remove_dir_all(&base).ok();
}
