// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A delete is announced only after the row is gone, never while it still
//! exists.
//!
//! A frontend re-reads the path on the announcement (the Nautilus extension
//! re-reads its emblem; the macOS File Provider stats the item). Finding the
//! node still present would make it re-assert a vanishing file — on macOS a
//! `didUpdate` that can resurrect a file the user just deleted. So the engine
//! emits the entry from `RemoveRows`, *after* the removal, not from the buffer
//! discard one step earlier, which would race it.
//!
//! Own test binary — it mutates the process-global XDG environment, so it must
//! not share a binary with another test (see `common::xdg_sandbox`).

mod common;

use std::time::Duration;
use wusel_core::provider::Invalidation;
use wusel_core::state::ROOT_INODE;

#[test]
fn a_delete_is_announced_as_gone_not_as_present() {
    let base = std::env::temp_dir().join(format!("wusel-mock-delann-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    common::xdg_sandbox(&base);
    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);

    // A file fully on the server, so the delete runs the whole path
    // (delete remote → discard buffer → remove rows).
    let node = engine.create(ROOT_INODE, "doomed.txt").unwrap();
    engine.write(node.inode, 0, b"bye").unwrap();
    engine.flush(node.inode).unwrap();
    engine.wait_for_uploads();

    let invalidations = engine.take_invalidations().expect("the channel exists");
    while invalidations.try_recv().is_ok() {} // drain the upload's announcements

    engine.remove(ROOT_INODE, "doomed.txt").expect("remove");

    // The delete must be announced, and when it is the node is already gone —
    // so a re-read answers "not here" (a delete), never the present node.
    let mut announced_gone = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match invalidations.recv_timeout(Duration::from_millis(100)) {
            Ok(Invalidation::Entry { path, .. }) if path == "doomed.txt" => {
                assert!(
                    engine.stat(node.inode).is_none(),
                    "the delete was announced while the row still existed — races the removal"
                );
                announced_gone = true;
                break;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        announced_gone,
        "the delete was never announced — the file keeps its old emblem until Nautilus quits"
    );
    assert!(
        engine.resolve("doomed.txt").unwrap().is_none(),
        "and it is gone"
    );

    std::fs::remove_dir_all(&base).ok();
}
