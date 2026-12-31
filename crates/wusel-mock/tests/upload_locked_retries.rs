// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A `423 Locked` on upload is retried, not parked.
//!
//! Nextcloud answers `423 Locked` while someone edits a file online (the Text or
//! Office app holds a WebDAV lock for the session). The lock is temporary, so the
//! upload must wait and retry — never park for good the way a permanent refusal
//! does. While it waits the record shows its own `locked` state (so every
//! frontend can say "locked", not "syncing" or "failed"), the user is told once,
//! and when the lock clears the edit lands on its own and the user is told it
//! resolved.
//!
//! The mock's `*.locked-once.*` marker refuses the first `PUT` with 423 and lets
//! the retry through, standing in for a lock that clears between attempts.
//!
//! Own test binary — it mutates process-global state (`WUSEL_UPLOAD_RETRY_SECS`
//! and the XDG environment), so it must not share a binary with another test.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wusel_core::desktop::{Desktop, Notice, Status};
use wusel_core::provider::FileState;
use wusel_core::state::{UploadState, ROOT_INODE};

/// A test OS-integration backend that records what the engine reports.
#[derive(Default)]
struct Recorder {
    notices: Mutex<Vec<Notice>>,
    statuses: Mutex<Vec<Status>>,
}
impl Desktop for Recorder {
    fn notify(&self, n: &Notice) {
        self.notices.lock().unwrap().push(n.clone());
    }
    fn set_status(&self, s: Status) {
        self.statuses.lock().unwrap().push(s);
    }
}

#[test]
fn a_locked_upload_is_shown_and_retried_to_a_clean_landing() {
    // Retry fast so the lock "clears" (the second attempt) lands well inside the
    // test's patience, without changing the behaviour under test.
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "1");

    let base = std::env::temp_dir().join(format!("wusel-mock-locked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    common::xdg_sandbox(&base);

    let mock = common::Mock::serve(&fixture);
    let recorder = Arc::new(Recorder::default());
    let engine = common::Engine::start_with(&mock.addr, Some(recorder.clone()));

    // The `.locked-once.` marker makes the first PUT return 423.
    let node = engine.create(ROOT_INODE, "memo.locked-once.txt").unwrap();
    engine.write(node.inode, 0, b"my edit").unwrap();
    engine.flush(node.inode).unwrap();

    // The first attempt is refused with 423: the record must turn `locked` —
    // retriable, not the terminal `error` of a parked upload — and show as such.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if engine.upload_state(node.inode) == Some(UploadState::Locked) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the 423 upload never became `locked` (state: {:?})",
            engine.upload_state(node.inode)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        engine.state(node.inode),
        Some(FileState::Locked),
        "a locked upload reads as `Locked`, not `Uploading` or `SyncError`"
    );
    assert!(
        recorder
            .notices
            .lock()
            .unwrap()
            .iter()
            .any(|n| matches!(n, Notice::UploadLocked { path } if path == "memo.locked-once.txt")),
        "the user is told the file is locked for online editing"
    );

    // The lock clears: the retry lands on its own, the record is cleared, and the
    // user is told it resolved — never a parked `UploadFailed`.
    engine.wait_for_uploads();
    assert_eq!(
        engine.upload_state(node.inode),
        None,
        "the retry landed and the pending record is gone"
    );
    assert_eq!(
        std::fs::read(fixture.join("memo.locked-once.txt")).unwrap(),
        b"my edit",
        "the edit reached the server"
    );

    let notices = recorder.notices.lock().unwrap();
    assert!(
        notices.iter().any(
            |n| matches!(n, Notice::UploadLockResolved { path } if path == "memo.locked-once.txt")
        ),
        "the user is told the lock resolved and the change uploaded"
    );
    assert!(
        !notices
            .iter()
            .any(|n| matches!(n, Notice::UploadFailed { .. })),
        "a lock must never be reported as a failed upload"
    );
    // The lock notice precedes its resolution.
    let locked_at = notices
        .iter()
        .position(|n| matches!(n, Notice::UploadLocked { .. }));
    let resolved_at = notices
        .iter()
        .position(|n| matches!(n, Notice::UploadLockResolved { .. }));
    assert!(
        locked_at < resolved_at,
        "the resolution is announced after the lock, not before"
    );
    drop(notices);

    std::fs::remove_dir_all(&base).ok();
}
