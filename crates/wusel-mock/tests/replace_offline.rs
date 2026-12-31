// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Without the server, a rename onto one of its files fails and changes nothing;
//! a temporary that never got there takes the name here, and its upload still
//! asserts the version it replaced once the server is back — with a restart, and
//! somebody else's changes to both documents, in between.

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
fn a_rename_without_the_server_loses_nothing() {
    let base = std::env::temp_dir().join(format!("wusel-mock-reploff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(fixture.join("sent.txt"), b"version 1").unwrap();
    std::fs::write(fixture.join("local.txt"), b"version 1").unwrap();
    common::xdg_sandbox(&base);
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "1");

    let mock = common::Mock::serve(&fixture);
    let addr = mock.addr.clone();
    let engine = common::Engine::start(&addr);

    for doc in ["sent.txt", "local.txt"] {
        engine.lookup(ROOT_INODE, doc).expect("known");
    }
    let save = |name: &str, content: &[u8]| {
        let tmp = engine.create(ROOT_INODE, name).expect("create");
        engine.write(tmp.inode, 0, content).expect("write");
        engine.flush(tmp.inode).expect("flush");
        tmp.inode
    };
    save("sent.txt.AbCdEf", b"my sent edit");
    engine.wait_for_uploads();
    let local = save(".goutputstream-AbCdEf", b"my local edit");

    drop(mock);
    let rename_sent = |engine: &common::Engine| {
        engine.rename(ROOT_INODE, "sent.txt.AbCdEf", ROOT_INODE, "sent.txt")
    };
    rename_sent(&engine).expect_err("the server cannot be asked");
    assert!(engine.lookup(ROOT_INODE, "sent.txt.AbCdEf").is_some());
    engine
        .rename(ROOT_INODE, ".goutputstream-AbCdEf", ROOT_INODE, "local.txt")
        .expect("this one is ours alone");
    engine.wait_until_upload_attempted(local);
    drop(engine);

    for doc in ["sent.txt", "local.txt"] {
        std::fs::write(fixture.join(doc), format!("their {doc}")).unwrap();
    }
    let _mock = common::Mock::serve_on(&fixture, &addr);
    let engine = common::Engine::start(&addr);
    rename_sent(&engine).expect("the server is back");
    engine.wait_for_uploads();

    let files = contents(&fixture);
    for wanted in [
        "their sent.txt",
        "their local.txt",
        "my sent edit",
        "my local edit",
    ] {
        assert_eq!(
            files.iter().filter(|(_, c)| c == wanted).count(),
            1,
            "{wanted:?}: {files:?}"
        );
    }

    std::fs::remove_dir_all(&base).ok();
}
