// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! The worst case of a folder's `folder_state`, measured over the socket.
//!
//! An unpinned folder's state is folded from the rows below it on every `stat`.
//! Most trees end that walk at once — an unlisted subfolder is decided without
//! descending, a mixed one at the first contrast — so the case worth timing is
//! a large, fully listed, *uniform* folder: every row is read. Two kinds, since
//! a cached file costs one more read (its ETag sidecar) than a missing one.
//!
//! Like `status_latency.rs`, not a benchmark and no wall-clock assertion (too
//! flaky in CI); it prints its numbers (`--nocapture`), which are what
//! `FOLDER_SCAN_BUDGET` and the table in the status-protocol page rest on.

use std::io::{BufReader, BufWriter, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wusel_core::config::Account;
use wusel_core::provider::Provider;
use wusel_core::state::StateDb;
use wusel_core::webdav::WebDavClient;
use wusel_ipc::wire::{self, FolderState, SyncState};
use wusel_ipc::{Request, Response};

/// Files per folder: just under the budget, so the walk reads every row and
/// still decides.
const FILES: usize = wusel_core::runtime::FOLDER_SCAN_BUDGET - 24;
/// Folders per kind, so one outlier does not make the number.
const FOLDERS: usize = 3;

fn xdg_sandbox(base: &Path) {
    let xdg = base.join("xdg");
    std::env::set_var("XDG_CONFIG_HOME", xdg.join("config"));
    std::env::set_var("XDG_STATE_HOME", xdg.join("state"));
    std::env::set_var("XDG_CACHE_HOME", xdg.join("cache"));
}

fn serve_mock(root: &Path) -> (String, tokio::runtime::Runtime) {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock listener");
    let addr = std_listener.local_addr().unwrap().to_string();
    std_listener.set_nonblocking(true).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let root = root.to_path_buf();
    rt.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        let _ = wusel_mock::serve(listener, root, "alice").await;
    });
    (addr, rt)
}

fn connect(socket: &Path) -> UnixStream {
    for _ in 0..100 {
        if let Ok(s) = UnixStream::connect(socket) {
            return s;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("socket never came up: {}", socket.display());
}

/// One request → its response header, plus a `bytes` frame's content if any.
fn call(
    r: &mut BufReader<UnixStream>,
    w: &mut BufWriter<UnixStream>,
    request: &Request,
) -> Response {
    wire::write_frame(w, &serde_json::to_vec(request).unwrap()).unwrap();
    w.flush().unwrap();
    let header = wire::read_frame(r).unwrap().expect("a response, not EOF");
    let response: Response = serde_json::from_slice(&header).unwrap();
    if let Response::Bytes { .. } = response {
        wire::read_frame(r).unwrap().expect("a content frame");
    }
    response
}

fn op(op: &str, path: &str) -> Request {
    Request {
        op: op.into(),
        path: path.into(),
        len: 16,
        ..Default::default()
    }
}

fn node(r: &mut BufReader<UnixStream>, w: &mut BufWriter<UnixStream>, path: &str) -> Response {
    match call(r, w, &op("stat", path)) {
        n @ Response::Node { .. } => n,
        other => panic!("expected a node for {path}, got {other:?}"),
    }
}

#[test]
fn folder_state_worst_case_cost() {
    let base = std::env::temp_dir().join(format!("wusel-ipc-flat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    xdg_sandbox(&base);

    let fixture = base.join("fixture");
    for kind in ["cold", "warm"] {
        for d in 0..FOLDERS {
            let dir = fixture.join(format!("{kind}-{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..FILES {
                std::fs::write(dir.join(format!("f{i:05}")), b"x").unwrap();
            }
        }
    }
    let (addr, _rt) = serve_mock(&fixture);

    let account = Account::new("default");
    let dav = WebDavClient::new(
        reqwest::Client::new(),
        &format!("http://{addr}"),
        "alice",
        "pw",
    );
    std::fs::create_dir_all(account.state_db_path().parent().unwrap()).unwrap();
    let state = StateDb::open(&account.state_db_path()).unwrap();
    let mut provider = Provider::new(dav, state, &account).unwrap();
    let events = wusel_ipc::Events::start(provider.take_invalidations().unwrap());
    let driver = Arc::new(
        wusel_ipc::Driver::start(provider, wusel_core::runtime::Pools::default()).unwrap(),
    );
    let socket = std::env::temp_dir().join(format!("wusel-ipc-flat-{}.sock", std::process::id()));
    let listener = wusel_ipc::bind(&socket).expect("bind the test socket");
    std::thread::spawn(move || {
        let _ = wusel_ipc::serve(driver, events, wusel_ipc::IpcDesktop::new(), listener);
    });
    let stream = connect(&socket);
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let mut w = BufWriter::new(stream);

    // List every folder (so the walk has rows to read), and read every file of
    // the "warm" ones whole (so every row is cached and costs its sidecar too).
    for kind in ["cold", "warm"] {
        for d in 0..FOLDERS {
            let dir = format!("/{kind}-{d}");
            match call(&mut r, &mut w, &op("enumerate", &dir)) {
                Response::Entries { ok, entries } => assert!(ok && entries.len() == FILES),
                other => panic!("expected entries, got {other:?}"),
            }
            if kind == "warm" {
                for i in 0..FILES {
                    call(&mut r, &mut w, &op("fetch", &format!("{dir}/f{i:05}")));
                }
            }
        }
    }
    // The cache fills in the background; wait for the last file of each.
    for d in 0..FOLDERS {
        let last = format!("/warm-{d}/f{:05}", FILES - 1);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !matches!(
            node(&mut r, &mut w, &last),
            Response::Node {
                state: Some(SyncState::Cached),
                ..
            }
        ) {
            assert!(Instant::now() < deadline, "{last} never became cached");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // Baseline: a file's stat, which walks nothing.
    let t = Instant::now();
    for d in 0..FOLDERS {
        node(&mut r, &mut w, &format!("/cold-{d}/f00000"));
    }
    let file = t.elapsed() / FOLDERS as u32;

    let mut report = Vec::new();
    for (kind, expect) in [
        ("cold", FolderState::OnlineOnly),
        ("warm", FolderState::Cached),
    ] {
        let t = Instant::now();
        for d in 0..FOLDERS {
            match node(&mut r, &mut w, &format!("/{kind}-{d}")) {
                Response::Node { folder_state, .. } => assert_eq!(folder_state, Some(expect)),
                _ => unreachable!(),
            }
        }
        let per_folder = t.elapsed() / FOLDERS as u32;
        let per_row_us = per_folder.saturating_sub(file).as_secs_f64() * 1e6 / FILES as f64;
        report.push((kind, expect, per_folder, per_row_us));
    }

    eprintln!("--- folder_state worst case: {FILES} rows/folder, {FOLDERS} folders/kind ---");
    eprintln!("file stat (baseline):   {file:?}");
    for (kind, expect, per_folder, per_row_us) in report {
        eprintln!("{kind} folder ({expect:?}): {per_folder:?}/folder  (~{per_row_us:.2} µs/row over baseline)");
    }

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_dir_all(&base);
}
