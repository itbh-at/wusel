// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Two quick saves through temporaries: the first is still uploading when the
//! second takes its place. What is left of the first — its buffer — must not turn
//! up as the content of another file, least of all of one that is then renamed
//! over a third and removed from the server.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_replaced_upload_leaves_nothing_behind() {
    let base = std::env::temp_dir().join(format!("wusel-mock-leftover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);
    engine.list(ROOT_INODE);

    for save in ["first save", "second save"] {
        let tmp = engine
            .create(ROOT_INODE, ".goutputstream-AbCdEf")
            .expect("create");
        engine.write(tmp.inode, 0, save.as_bytes()).expect("write");
        engine.flush(tmp.inode).expect("flush");
        engine
            .rename(ROOT_INODE, ".goutputstream-AbCdEf", ROOT_INODE, "doc.txt")
            .expect("rename");
    }
    engine.wait_for_uploads();
    assert_eq!(
        std::fs::read(fixture.join("doc.txt")).unwrap(),
        b"second save"
    );
    let scratch = wusel_core::config::Account::new("default")
        .cache_dir()
        .join("scratch");
    let left: Vec<_> = std::fs::read_dir(&scratch)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();

    engine.remove(ROOT_INODE, "doc.txt").expect("remove");
    for name in ["f1.txt", "f2.txt"] {
        std::fs::write(fixture.join(name), format!("foreign {name}")).unwrap();
        engine.wait_until_listed(name);
    }
    engine
        .rename(ROOT_INODE, "f1.txt", ROOT_INODE, "f2.txt")
        .expect("rename");
    assert_eq!(
        std::fs::read_to_string(fixture.join("f2.txt")).unwrap(),
        "foreign f1.txt"
    );
    assert!(left.is_empty(), "write buffers left behind: {left:?}");

    std::fs::remove_dir_all(&base).ok();
}
