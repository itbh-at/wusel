// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Shared by the tests that run a substrate without a server.

use wusel_core::model::RemoteEntry;
use wusel_core::state::{NodeRow, StateDb, ROOT_INODE};

/// Record an empty file `name` in the root, as a server listing would. Not
/// `insert_local_file`: a file only this machine has is cleared when the
/// substrate starts, unless its upload is owed.
pub fn seed_file(db: &mut StateDb, name: &str) -> NodeRow {
    let entry = RemoteEntry {
        path: name.to_string(),
        is_dir: false,
        size: 0,
        etag: "v1".to_string(),
        mtime: 0,
        file_id: Some(1),
        permissions: String::new(),
        mount_type: String::new(),
        is_mount_root: false,
    };
    db.reconcile_children(ROOT_INODE, "", &[entry])
        .expect("record the file");
    db.child_by_name(ROOT_INODE, name)
        .expect("look the file up")
        .expect("the file just recorded")
}
