// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! The server carries out a rename, but only the answer gets lost behind a
//! gateway. A `MOVE` counts as done if nothing is left at the old name. An upload
//! in place of another file cannot be told from a failure, so that rename fails —
//! and repeating it must find our own bytes, not a conflict.

mod common;

use wusel_core::state::ROOT_INODE;

fn contents(dir: &std::path::Path) -> Vec<(String, String)> {
    let mut all: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                String::from_utf8(std::fs::read(e.path()).unwrap()).unwrap(),
            )
        })
        .collect();
    all.sort();
    all
}

#[test]
fn a_rename_whose_answer_was_lost_is_neither_undone_nor_a_conflict() {
    let base = std::env::temp_dir().join(format!("wusel-mock-mvlost-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(fixture.join("dir")).unwrap();
    std::fs::write(fixture.join("dir/inner.txt"), b"inner").unwrap();
    std::fs::write(fixture.join("doc.lost-once.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    let dir = engine.lookup(ROOT_INODE, "dir").expect("known");
    engine
        .rename(ROOT_INODE, "dir", ROOT_INODE, "dir.lost-once")
        .expect("the folder has moved");
    let moved = engine.lookup(ROOT_INODE, "dir.lost-once").expect("moved");
    assert_eq!(moved.inode, dir.inode);
    assert!(engine.lookup(moved.inode, "inner.txt").is_some());
    std::fs::remove_dir_all(fixture.join("dir.lost-once")).unwrap();

    engine
        .lookup(ROOT_INODE, "doc.lost-once.txt")
        .expect("known");
    let tmp = engine.create(ROOT_INODE, "doc.AbCdEf").expect("create");
    engine.write(tmp.inode, 0, b"my edit").expect("write");
    engine.flush(tmp.inode).expect("flush");
    engine.wait_for_uploads();
    let rename = || engine.rename(ROOT_INODE, "doc.AbCdEf", ROOT_INODE, "doc.lost-once.txt");
    rename().expect_err("nobody knows whether it landed");
    assert!(
        contents(&fixture).contains(&("doc.AbCdEf".into(), "my edit".into())),
        "the source stays until its content is known to be safe"
    );
    rename().expect("rename again");
    engine.wait_for_uploads();
    assert_eq!(
        contents(&fixture),
        [("doc.lost-once.txt".to_string(), "my edit".to_string())]
    );

    std::fs::remove_dir_all(&base).ok();
}
