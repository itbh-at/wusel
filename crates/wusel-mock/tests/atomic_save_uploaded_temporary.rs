// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Saving through a temporary file that has already reached the server when it is
//! renamed over the document — `QSaveFile`'s `name.XXXXXX`, LibreOffice, `sed -i`.
//!
//! That must be an update of the document's content, checked against the version
//! we know. A server-side `MOVE` replaces whatever the document holds by then,
//! unchecked, and costs it its file id, shares and versions.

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
fn a_save_through_an_uploaded_temporary_updates_the_document_or_keeps_both() {
    let base = std::env::temp_dir().join(format!("wusel-mock-qsave-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("report.txt"), b"version 1").unwrap();
    std::fs::write(fixture.join("shared.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    // Undisturbed: the document gets the new content, the temporary goes.
    engine.lookup(ROOT_INODE, "report.txt").expect("known");
    engine.lookup(ROOT_INODE, "shared.txt").expect("known");
    let save = |name: &str, content: &[u8]| {
        let tmp = engine.create(ROOT_INODE, name).expect("create");
        engine.write(tmp.inode, 0, content).expect("write");
        engine.flush(tmp.inode).expect("flush");
        engine.wait_for_uploads();
        assert!(fixture.join(name).exists(), "the temporary was uploaded");
    };
    save("report.txt.AbCdEf", b"my edit");
    engine
        .rename(ROOT_INODE, "report.txt.AbCdEf", ROOT_INODE, "report.txt")
        .expect("rename onto the document");
    engine.wait_for_uploads();
    let expect = |files: &[(&str, &str)]| {
        let files: Vec<_> = files
            .iter()
            .map(|(n, c)| (n.to_string(), c.to_string()))
            .collect();
        assert_eq!(on_server(&fixture), files);
    };
    expect(&[("report.txt", "my edit"), ("shared.txt", "version 1")]);
    let doc = engine.lookup(ROOT_INODE, "report.txt").expect("there");
    assert_eq!(engine.read(doc.inode, 0, 64).unwrap(), b"my edit");
    assert_eq!(
        wusel_mock::REPLACING_MOVES.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the document was deleted and replaced instead of updated"
    );

    // And again: the version just written is the one the next save rests on.
    save("report.txt.GhIjKl", b"my second edit");
    engine
        .rename(ROOT_INODE, "report.txt.GhIjKl", ROOT_INODE, "report.txt")
        .expect("rename onto the document");
    engine.wait_for_uploads();
    expect(&[
        ("report.txt", "my second edit"),
        ("shared.txt", "version 1"),
    ]);

    // Somebody else saved the document in the meantime: both versions survive.
    save("shared.txt.AbCdEf", b"my edit");
    std::fs::write(fixture.join("shared.txt"), b"their version 2").unwrap();
    engine
        .rename(ROOT_INODE, "shared.txt.AbCdEf", ROOT_INODE, "shared.txt")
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
    assert!(
        !files.iter().any(|(n, _)| n == "shared.txt.AbCdEf"),
        "the temporary was left behind: {files:?}"
    );
    let doc = engine.lookup(ROOT_INODE, "shared.txt").expect("there");
    assert_eq!(
        engine.read(doc.inode, 0, 64).unwrap(),
        b"their version 2",
        "the name reads as what the server holds"
    );

    std::fs::remove_dir_all(&base).ok();
}
