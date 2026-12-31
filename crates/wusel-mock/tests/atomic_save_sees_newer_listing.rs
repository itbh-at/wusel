// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A save through a temporary file while somebody else saves the same document,
//! and a listing tells us so before the temporary is renamed.
//!
//! The listing that follows the temporary's own first upload is enough for that.
//! Knowing of their version is not having seen it: the save was written before, so
//! it must end up beside that version, not in its place. A version that was
//! listed before the save began is what the user opened, and is replaced.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_version_listed_during_a_save_is_kept() {
    let base = std::env::temp_dir().join(format!("wusel-mock-newer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    let docs = [
        "own.txt",
        "synced.txt",
        "local.txt",
        "before.txt",
        "old.txt",
    ];
    for doc in docs {
        std::fs::write(fixture.join(doc), b"version 1").unwrap();
    }
    std::fs::create_dir(fixture.join("elsewhere")).unwrap();
    std::fs::write(fixture.join("elsewhere/old.txt"), b"never opened").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);
    let their = |doc: &str| std::fs::write(fixture.join(doc), b"their version 2").unwrap();
    let create = |engine: &common::Engine, name: &str| {
        let tmp = engine.create(ROOT_INODE, name).expect("create");
        engine.write(tmp.inode, 0, b"my edit").expect("write");
        engine.flush(tmp.inode).expect("flush");
        engine.wait_for_uploads();
    };
    let rename = |engine: &common::Engine, from: &str, dir: u64, to: &str| {
        engine.rename(ROOT_INODE, from, dir, to).expect("rename");
        engine.wait_for_uploads();
    };
    let read = |path: &str| std::fs::read_to_string(fixture.join(path)).unwrap();
    let copies = |stem: &str| -> Vec<String> {
        std::fs::read_dir(&fixture)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(stem) && n.contains("conflicted copy"))
            .collect()
    };
    let expect_both = |stem: &str| {
        assert_eq!(read(&format!("{stem}.txt")), "their version 2");
        let copies = copies(stem);
        assert_eq!(copies.len(), 1, "one copy of ours: {copies:?}");
        assert_eq!(read(&copies[0]), "my edit");
    };

    // The temporary's own upload lists the directory.
    let was = engine.lookup(ROOT_INODE, "own.txt").unwrap();
    their("own.txt");
    create(&engine, "own.txt.AbCdEf");
    assert_ne!(
        engine.stat(was.inode).unwrap().etag,
        was.etag,
        "the row knows of their version, or this tests nothing"
    );
    rename(&engine, "own.txt.AbCdEf", ROOT_INODE, "own.txt");
    expect_both("own");

    // The syncer does, for a temporary that is uploaded and for one that is not.
    for (doc, tmp) in [
        ("synced", "synced.txt.AbCdEf"),
        ("local", ".goutputstream-AbCdEf"),
    ] {
        let name = format!("{doc}.txt");
        let was = engine.lookup(ROOT_INODE, &name).unwrap();
        create(&engine, tmp);
        their(&name);
        engine.wait_until_stale(&name, &was.etag);
        rename(&engine, tmp, ROOT_INODE, &name);
        expect_both(doc);
    }

    // They created the document itself in the meantime.
    create(&engine, "new.txt.AbCdEf");
    their("new.txt");
    engine.wait_until_listed("new.txt");
    rename(&engine, "new.txt.AbCdEf", ROOT_INODE, "new.txt");
    expect_both("new");

    // Changed on another device before the save began: an ordinary save.
    let was = engine.lookup(ROOT_INODE, "before.txt").unwrap();
    their("before.txt");
    engine.wait_until_stale("before.txt", &was.etag);
    create(&engine, "before.txt.AbCdEf");
    rename(&engine, "before.txt.AbCdEf", ROOT_INODE, "before.txt");
    assert_eq!(read("before.txt"), "my edit");
    assert!(copies("before").is_empty());

    // A file written here, moved over one in a folder nobody has looked into yet.
    create(&engine, "draft.txt");
    let elsewhere = engine.lookup(ROOT_INODE, "elsewhere").unwrap();
    engine.lookup(elsewhere.inode, "old.txt").unwrap();
    rename(&engine, "draft.txt", elsewhere.inode, "old.txt");
    assert_eq!(read("elsewhere/old.txt"), "my edit");
    assert_eq!(
        std::fs::read_dir(fixture.join("elsewhere"))
            .unwrap()
            .count(),
        1
    );

    // A file from the server, moved over one that was changed just now.
    let was = engine.lookup(ROOT_INODE, "own.txt").unwrap();
    std::fs::write(fixture.join("own.txt"), b"version 3").unwrap();
    engine.wait_until_stale("own.txt", &was.etag);
    rename(&engine, "old.txt", ROOT_INODE, "before.txt");
    assert_eq!(read("before.txt"), "version 1");
    assert!(copies("before").is_empty());

    std::fs::remove_dir_all(&base).ok();
}
