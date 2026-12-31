// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! `rm` of a file somebody else has saved in the meantime fails with `EBUSY`
//! and leaves their version alone — through a real mount, because the kernel
//! repeats an operation by itself for some errors (`ESTALE`), which would turn
//! the refusal into a delete.
//!
//! Needs `/dev/fuse`, so it runs only on Linux (the podman container).
#![cfg(target_os = "linux")]

mod common;

#[test]
fn rm_of_a_version_not_seen_here_is_refused() {
    let m = common::MountFixture::start("delunseen");
    let (here, there) = (m.mnt.join("Notes.txt"), m.fixture.join("Notes.txt"));
    assert_eq!(std::fs::read(&here).unwrap(), b"hello");

    std::fs::write(&there, b"their version 2").unwrap();
    let err = std::fs::remove_file(&here).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::ResourceBusy, "{err:?}");
    assert_eq!(std::fs::read(&there).unwrap(), b"their version 2");

    common::eventually("the folder is listed again and rm goes through", || {
        std::fs::remove_file(&here).is_ok()
    });
    assert!(!there.exists());
}
