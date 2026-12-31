// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! The end of an upload is announced, like its start.
//!
//! The Nautilus extension caches each file's state until the daemon names the
//! path again, and that cache lives as long as the Nautilus process — which
//! outlives every window. Only the start of an upload used to be announced, so
//! a file that had long reached the server kept its "uploading" emblem.
//!
//! The test plays the extension: it re-reads a file's state whenever an entry
//! for it is announced, and must end up showing what the engine reports.

mod common;

use std::time::Duration;
use wusel_core::provider::{FileState, Invalidation};
use wusel_core::state::ROOT_INODE;

#[test]
fn a_landed_upload_leaves_no_uploading_emblem_behind() {
    let base = std::env::temp_dir().join(format!("wusel-mock-upann-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    common::xdg_sandbox(&base);
    let mock = common::Mock::serve(&fixture);
    let mut engine = common::Engine::start(&mock.addr);
    let invalidations = engine.take_invalidations().expect("the channel exists");

    let node = engine.create(ROOT_INODE, "report.pdf").unwrap();
    engine.write(node.inode, 0, b"signed").unwrap();
    engine.flush(node.inode).unwrap();

    // What the extension would draw: its state as of the last announcement.
    let mut shown = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match invalidations.recv_timeout(Duration::from_millis(100)) {
            Ok(Invalidation::Entry { path, .. }) if path == "report.pdf" => {
                shown = engine.state(node.inode);
            }
            Ok(_) => {}
            Err(_) if engine.upload_state(node.inode).is_none() => break,
            Err(_) => {}
        }
    }
    engine.wait_for_uploads();
    // Anything announced while settling still counts.
    while let Ok(inv) = invalidations.try_recv() {
        if matches!(&inv, Invalidation::Entry { path, .. } if path == "report.pdf") {
            shown = engine.state(node.inode);
        }
    }

    assert_eq!(engine.upload_state(node.inode), None, "the upload landed");
    assert_ne!(
        shown,
        Some(FileState::Uploading),
        "the upload landed but was never announced — the emblem stays at uploading"
    );
    assert_eq!(shown, engine.state(node.inode));

    std::fs::remove_dir_all(&base).ok();
}
