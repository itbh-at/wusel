// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! An uploaded temporary is renamed over a document that has an unsent edit of its
//! own, after somebody else's newer version of it was listed. The user has been
//! looking at that edit, not at the newer version, so the rename must not claim to
//! replace the latter.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_version_newer_than_the_open_edit_is_not_replaced() {
    let base = std::env::temp_dir().join(format!("wusel-mock-tgtedit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("doc.txt"), b"doc version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);

    let doc = engine.lookup(ROOT_INODE, "doc.txt").expect("known");
    engine.write(doc.inode, 0, b"Doc").expect("write");
    std::fs::write(fixture.join("doc.txt"), b"their doc version 2").unwrap();
    engine.wait_until_stale("doc.txt", &doc.etag);

    let tmp = engine.create(ROOT_INODE, "doc.txt.AbCdEf").expect("create");
    engine
        .write(tmp.inode, 0, b"Doc version 1 plus")
        .expect("write");
    engine.flush(tmp.inode).expect("flush");
    engine.wait_for_uploads();
    engine
        .rename(ROOT_INODE, "doc.txt.AbCdEf", ROOT_INODE, "doc.txt")
        .expect("rename onto the document");
    engine.wait_for_uploads();

    let everywhere: Vec<String> = std::fs::read_dir(&fixture)
        .unwrap()
        .map(|e| String::from_utf8(std::fs::read(e.unwrap().path()).unwrap()).unwrap())
        .collect();
    for wanted in ["their doc version 2", "Doc version 1 plus"] {
        assert!(
            everywhere.iter().any(|c| c == wanted),
            "{wanted:?} is gone: {everywhere:?}"
        );
    }

    std::fs::remove_dir_all(&base).ok();
}
