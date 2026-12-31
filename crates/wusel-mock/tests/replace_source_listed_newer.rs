// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! `mv a b` over an existing `b` while `a` has an edit that is not on the server
//! yet, and somebody has saved a newer `a` there. What `b` gets is the edit, which
//! was made from the older version — so the newer one is copied nowhere, and must
//! not be removed just because a listing has already told us about it.

mod common;

use wusel_core::state::ROOT_INODE;

fn contents(dir: &std::path::Path) -> Vec<(String, String)> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                String::from_utf8(std::fs::read(e.path()).unwrap()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn a_newer_source_version_we_only_listed_is_not_removed() {
    let base = std::env::temp_dir().join(format!("wusel-mock-srclisted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    // The first upload of a `.fail-once` file fails.
    let sources = ["open.txt", "closed.fail-once"];
    for name in sources {
        std::fs::write(fixture.join(name), format!("{name} version 1")).unwrap();
        std::fs::write(fixture.join(format!("{name}.target")), b"b").unwrap();
    }
    common::xdg_sandbox(&base);
    // No retry may slip in between.
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "3600");

    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);

    for name in sources {
        let source = engine.lookup(ROOT_INODE, name).expect("known");
        engine.write(source.inode, 0, b"EDIT").expect("write");
        if name != "open.txt" {
            engine.flush(source.inode).expect("flush");
            engine.wait_until_upload_attempted(source.inode);
        }
        std::fs::write(fixture.join(name), format!("their {name} version 2")).unwrap();
        engine.wait_until_stale(name, &source.etag);

        engine
            .rename(ROOT_INODE, name, ROOT_INODE, &format!("{name}.target"))
            .expect("rename");

        let everywhere = contents(&fixture);
        for wanted in [
            format!("their {name} version 2"),
            format!("EDIT{} version 1", &name[4..]),
        ] {
            assert!(
                everywhere.iter().any(|(_, c)| *c == wanted),
                "{wanted:?} is gone: {everywhere:?}"
            );
        }
    }

    std::fs::remove_dir_all(&base).ok();
}
