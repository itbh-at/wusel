// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! An uploaded temporary is renamed over a document somebody else has changed,
//! while the editor still has it open with unsaved writes. Their version stays
//! under the name and ours goes into a copy — and the editor's next save must not
//! then take their version for the one it was based on and overwrite it.

mod common;

use wusel_core::state::ROOT_INODE;

#[test]
fn a_buffer_still_open_after_a_conflicted_replace_does_not_overwrite() {
    let base = std::env::temp_dir().join(format!("wusel-mock-replaceopen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("shared.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let engine = common::Engine::start(&mock.addr);

    engine.lookup(ROOT_INODE, "shared.txt").expect("known");
    let tmp = engine
        .create(ROOT_INODE, "shared.txt.AbCdEf")
        .expect("create");
    engine.write(tmp.inode, 0, b"my edit").expect("write");
    engine.flush(tmp.inode).expect("flush");
    engine.wait_for_uploads();

    // Written to again, not yet flushed.
    engine.write(tmp.inode, 7, b", continued").expect("write");
    std::fs::write(fixture.join("shared.txt"), b"their version 2").unwrap();
    engine
        .rename(ROOT_INODE, "shared.txt.AbCdEf", ROOT_INODE, "shared.txt")
        .expect("rename onto the document");

    engine.write(tmp.inode, 18, b", and more").expect("write");
    engine.flush(tmp.inode).expect("flush");
    engine.wait_for_uploads();

    let files: Vec<(String, String)> = std::fs::read_dir(&fixture)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                String::from_utf8(std::fs::read(e.path()).unwrap()).unwrap(),
            )
        })
        .collect();
    assert!(
        files.contains(&("shared.txt".into(), "their version 2".into())),
        "their version was overwritten: {files:?}"
    );
    assert!(
        files
            .iter()
            .any(|(_, c)| c == "my edit, continued, and more"),
        "our last save was lost: {files:?}"
    );

    std::fs::remove_dir_all(&base).ok();
}
