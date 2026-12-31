// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A new file whose first upload failed, and somebody else's file of the same name
//! that is listed before the retry. The row then describes their file, but our
//! bytes were not made from it: the retry must not replace it — and neither must
//! an editor's temporary that takes the place of our unsent file.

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
fn a_retried_create_does_not_replace_a_file_listed_meanwhile() {
    let base = std::env::temp_dir().join(format!("wusel-mock-createmeets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    common::xdg_sandbox(&base);
    // The retry is ours to time.
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "3600");

    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);

    for name in ["retried.fail-once", "local.fail-once", "sent.fail-once"] {
        let ours = engine.create(ROOT_INODE, name).expect("create");
        engine.write(ours.inode, 0, b"mine").expect("write");
        engine.flush(ours.inode).expect("flush");
        engine.wait_until_upload_attempted(ours.inode);

        let theirs = format!("theirs, {name}");
        std::fs::write(fixture.join(name), &theirs).unwrap();
        engine.wait_until_stale(name, "");

        // What gets published, and as which file.
        let (inode, wanted) = if name.starts_with("retried") {
            (ours.inode, "mine")
        } else {
            let tmp = format!("{name}.AbCdEf");
            let next = engine.create(ROOT_INODE, &tmp).expect("create");
            engine.write(next.inode, 0, b"mine, 2nd").expect("write");
            if name.starts_with("sent") {
                engine.flush(next.inode).expect("flush");
                while engine.upload_state(next.inode).is_some() {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
            let rename = || engine.rename(ROOT_INODE, &tmp, ROOT_INODE, name);
            // A conflicted copy has a `.fail-once` name of its own, and a rename
            // that has to make one itself fails with it.
            if rename().is_err() {
                rename().expect("rename");
            }
            (next.inode, "mine, 2nd")
        };
        // For the same reason an upload may need more than one attempt.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !contents(&fixture).iter().any(|(_, c)| c == wanted) {
            assert!(
                std::time::Instant::now() < deadline,
                "{name}: ours never arrived: {:?}",
                contents(&fixture)
            );
            engine.flush(inode).expect("flush");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            contents(&fixture).contains(&(name.into(), theirs)),
            "their file was replaced: {:?}",
            contents(&fixture)
        );
        for (copy, _) in contents(&fixture) {
            std::fs::remove_file(fixture.join(copy)).unwrap();
        }
    }

    std::fs::remove_dir_all(&base).ok();
}
