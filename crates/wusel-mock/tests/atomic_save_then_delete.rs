// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A program saves by writing a temporary file and renaming it over the document
//! at once. The upload has told us the version, but no listing has named the file
//! id yet. What the user does next is about their own version: nothing here may be
//! taken for somebody else's.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn after_an_atomic_save_the_document_is_at_our_own_version() {
    let base = std::env::temp_dir().join(format!("wusel-mock-atomicdel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    let names = ["removed.txt", "twice.txt", "backup.txt", "in-place.txt"];
    for name in names {
        std::fs::write(fixture.join(name), b"version 1").unwrap();
    }
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);
    engine.list(ROOT_INODE);
    let save = |name: &str, content: &[u8]| {
        let temp = format!("{name}.new");
        let node = engine.create(ROOT_INODE, &temp).expect("create").inode;
        engine.write(node, 0, content).unwrap();
        engine.flush(node).unwrap();
        engine
            .rename(ROOT_INODE, &temp, ROOT_INODE, name)
            .expect("rename over the document");
    };

    save("removed.txt", b"version 2");
    assert_eq!(engine.remove(ROOT_INODE, "removed.txt"), Ok(()));

    save("twice.txt", b"version 2");
    save("twice.txt", b"version 3");
    assert_eq!(engine.remove(ROOT_INODE, "twice.txt"), Ok(()));

    // The next save goes through a backup, as vim does it.
    save("backup.txt", b"version 2");
    engine
        .rename(ROOT_INODE, "backup.txt", ROOT_INODE, "backup.txt~")
        .unwrap();
    let new = engine.create(ROOT_INODE, "backup.txt").unwrap().inode;
    engine.write(new, 0, b"version 3").unwrap();
    engine.flush(new).unwrap();
    assert_eq!(engine.remove(ROOT_INODE, "backup.txt~"), Ok(()));

    // Or it goes into the file itself.
    save("in-place.txt", b"version 2");
    let doc = engine.lookup(ROOT_INODE, "in-place.txt").unwrap().inode;
    engine.truncate(doc, 0).unwrap();
    engine.write(doc, 0, b"version 3").unwrap();
    engine.flush(doc).unwrap();
    engine.wait_for_uploads();

    let mut left: Vec<_> = std::fs::read_dir(&fixture)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["backup.txt", "in-place.txt"]);
    for name in left {
        assert_eq!(std::fs::read(fixture.join(&name)).unwrap(), b"version 3");
    }

    std::fs::remove_dir_all(&base).ok();
}
