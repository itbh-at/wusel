// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A temporary written offline is renamed over a document, and the session ends
//! before that rename has done anything else.
//!
//! The upload still owed for it replaces the document from then on. The record of
//! it says so as soon as the rename is done, not only once an upload has started.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn an_owed_upload_knows_what_it_replaces_as_soon_as_it_is_renamed() {
    let base = std::env::temp_dir().join(format!("wusel-mock-renres-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("doc.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "1");

    let mock = common::Mock::serve(&fixture);
    let addr = mock.addr.clone();
    let engine = common::Engine::start(&addr);
    engine.lookup(ROOT_INODE, "doc.txt").expect("known");
    drop(mock);
    let tmp = engine.create(ROOT_INODE, "doc.txt.AbCdEf").expect("create");
    engine.write(tmp.inode, 0, b"my edit").expect("write");
    engine.flush(tmp.inode).expect("flush");
    engine.wait_until_upload_attempted(tmp.inode);
    drop(engine);

    let engine = common::Engine::start(&addr);
    engine
        .rename(ROOT_INODE, "doc.txt.AbCdEf", ROOT_INODE, "doc.txt")
        .expect("rename onto the document");
    drop(engine);

    let _mock = common::Mock::serve_on(&fixture, &addr);
    let engine = common::Engine::start(&addr);
    engine.wait_for_uploads();
    assert_eq!(std::fs::read(fixture.join("doc.txt")).unwrap(), b"my edit");
    assert_eq!(
        std::fs::read_dir(&fixture).unwrap().count(),
        1,
        "a conflicted copy with nobody else involved"
    );

    std::fs::remove_dir_all(&base).ok();
}
