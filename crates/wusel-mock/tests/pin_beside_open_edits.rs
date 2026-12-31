// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! `wusel pin`, `update` and `unpin` run in a process of their own beside the
//! daemon, with a `Provider` over the same state and the same write buffers. An
//! edit that is open in the daemon and not saved yet is on no record, so to them
//! it looks like something an earlier session left behind. They must leave it
//! alone; only the process that runs the engine clears leftovers.

mod common;

use wusel_core::config::Account;
use wusel_core::provider::Provider;
use wusel_core::state::{StateDb, ROOT_INODE};
use wusel_core::webdav::WebDavClient;

/// What each of the three commands builds for itself.
fn provider_beside(addr: &str) -> Provider {
    let account = Account::new("default");
    let dav = WebDavClient::new(
        reqwest::Client::new(),
        &format!("http://{addr}"),
        "alice",
        "pw",
    );
    let state = StateDb::open(&account.state_db_path()).unwrap();
    Provider::new(dav, state, &account).unwrap()
}

#[test]
fn pinning_beside_the_daemon_leaves_its_open_edits_alone() {
    let base = std::env::temp_dir().join(format!("wusel-mock-beside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("doc.txt"), b"version 1").unwrap();
    std::fs::write(fixture.join("other.txt"), b"other").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);
    let doc = engine.lookup(ROOT_INODE, "doc.txt").unwrap().inode;
    engine.write(doc, 8, b"2").expect("edit an existing file");
    let new = engine.create(ROOT_INODE, "new.txt").unwrap().inode;
    engine.write(new, 0, b"ne").expect("write a new file");
    let empty = engine.create(ROOT_INODE, "empty.txt").unwrap().inode;

    assert_eq!(provider_beside(&mock.addr).pin("other.txt").unwrap(), 1);
    assert_eq!(provider_beside(&mock.addr).refresh("other.txt").unwrap(), 0);
    assert!(!provider_beside(&mock.addr).unpin("other.txt").unwrap());

    // The programs go on writing, and close.
    engine.write(new, 2, b"w").expect("go on writing");
    engine.write(empty, 0, b"filled").expect("start writing");
    for object in [doc, new, empty] {
        engine.flush(object).expect("flush");
    }
    engine.wait_for_uploads();
    for (name, content) in [
        ("doc.txt", "version 2"),
        ("new.txt", "new"),
        ("empty.txt", "filled"),
        ("other.txt", "other"),
    ] {
        assert_eq!(
            std::fs::read_to_string(fixture.join(name)).ok().as_deref(),
            Some(content),
            "{name} on the server"
        );
    }

    // A start of the engine still clears what was never saved: the buffer, and
    // the file that existed nowhere else.
    let unsaved = engine.create(ROOT_INODE, "unsaved.txt").unwrap().inode;
    engine.write(unsaved, 0, b"never saved").expect("write");
    let buffer = Account::new("default")
        .cache_dir()
        .join("scratch")
        .join(unsaved.to_string());
    assert!(buffer.exists());
    drop(engine);
    let engine = common::Engine::start(&mock.addr);
    assert!(!buffer.exists(), "the leftover buffer is cleared");
    assert!(engine.lookup(ROOT_INODE, "unsaved.txt").is_none());

    std::fs::remove_dir_all(&base).ok();
}
