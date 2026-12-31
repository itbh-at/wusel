// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! A locked upload lands on its own under the IPC driver's **synchronous**
//! write-back — no restart needed.
//!
//! The macOS File Provider drives this driver, where `publish` waits for the
//! upload (`async_upload = false`). A `423 Locked` makes that `publish` fail and
//! leaves a retriable `locked` record. Nothing in the foreground will revisit it,
//! so the driver keeps the uploader's standing retry loop (`retry_in_background`)
//! even in synchronous mode: when the lock clears, the edit uploads by itself.
//!
//! The mock's `*.locked-once.*` marker refuses the first `PUT` with 423 and lets
//! the retry through — a lock that clears between attempts.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wusel_core::config::Account;
use wusel_core::provider::Provider;
use wusel_core::state::StateDb;
use wusel_core::webdav::WebDavClient;
use wusel_ipc::{Client, Request, Response};

/// Point XDG at a throwaway location; sound because this binary has a single
/// `#[test]` and this is its first statement (see `serve_write.rs`).
fn xdg_sandbox(base: &Path) {
    let xdg = base.join("xdg");
    std::env::set_var("XDG_CONFIG_HOME", xdg.join("config"));
    std::env::set_var("XDG_STATE_HOME", xdg.join("state"));
    std::env::set_var("XDG_CACHE_HOME", xdg.join("cache"));
}

/// An in-process wusel-mock WebDAV server over `root` as user `alice`. The
/// returned runtime must outlive the server. Modelled on `serve_write.rs`.
fn serve_mock(root: &Path) -> (String, tokio::runtime::Runtime) {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock listener");
    let addr = std_listener
        .local_addr()
        .expect("mock listener addr")
        .to_string();
    std_listener.set_nonblocking(true).expect("set_nonblocking");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build mock runtime");
    let root = root.to_path_buf();
    rt.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
        let _ = wusel_mock::serve(listener, root, "alice").await;
    });
    (addr, rt)
}

fn connect(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Client::connect(socket) {
            Ok(client) => return client,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("could not connect to {}: {e}", socket.display()),
        }
    }
}

fn one(client: &mut Client, request: Request) -> Response {
    client.call(&request).expect("request over the socket").0
}

#[test]
fn a_locked_upload_retries_to_the_server_without_a_restart() {
    // Retry fast so the second attempt (the cleared lock) lands promptly.
    std::env::set_var("WUSEL_UPLOAD_RETRY_SECS", "1");

    let base = std::env::temp_dir().join(format!("wusel-ipc-locked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    xdg_sandbox(&base);

    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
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

    let socket = std::env::temp_dir().join(format!("wusel-ipc-locked-{}.sock", std::process::id()));
    let listener = wusel_ipc::bind(&socket).expect("bind the test socket");
    std::thread::spawn(move || {
        let _ = wusel_ipc::serve(driver, events, wusel_ipc::IpcDesktop::new(), listener);
    });

    let mut client = connect(&socket);
    let content = b"the edit that was locked\n";
    let name = "memo.locked-once.txt";

    one(
        &mut client,
        Request {
            op: "create".into(),
            path: format!("/{name}"),
            ..Default::default()
        },
    );
    client
        .call_write(
            &Request {
                op: "write".into(),
                path: format!("/{name}"),
                ..Default::default()
            },
            content,
        )
        .expect("write over the socket");

    // Synchronous publish: the first PUT is refused with 423, so publish does
    // *not* report success and the file is not on the server yet.
    let published = one(
        &mut client,
        Request {
            op: "publish".into(),
            path: format!("/{name}"),
            ..Default::default()
        },
    );
    assert!(
        !matches!(published, Response::Done { ok: true }),
        "the first publish is blocked by the lock, not an immediate success"
    );
    assert!(
        !fixture.join(name).exists(),
        "nothing on the server while the lock holds"
    );

    // No restart, no second publish call: the driver's standing retry loop must
    // land it on its own once the lock clears.
    let deadline = Instant::now() + Duration::from_secs(8);
    while !fixture.join(name).exists() {
        assert!(
            Instant::now() < deadline,
            "the locked upload never retried to the server — the standing loop is not running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::read(fixture.join(name)).unwrap(),
        content,
        "the server has exactly the edit that was locked"
    );

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_dir_all(&base);
}
