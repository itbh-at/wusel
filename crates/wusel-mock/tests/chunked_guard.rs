// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! What a chunked upload's final `MOVE` may do to the file it lands on. The
//! upload can run for minutes, so the server has to check the target when it
//! assembles the file; and an answer that is not a clean success must neither
//! pass for one nor hide one.
//!
//! These drive [`WebDavClient`] directly and never touch an account, so they are
//! not bound by the one-test-per-binary rule of `common::xdg_sandbox`.

mod common;

use std::path::PathBuf;

use wusel_core::webdav::{Precondition, PutResult, WebDavClient, CHUNK_SIZE};
use wusel_core::{Error, Result};
use wusel_mock::RACED_BYTE;

struct Setup {
    base: PathBuf,
    fixture: PathBuf,
    source: PathBuf,
    data: Vec<u8>,
    dav: WebDavClient,
    mock: common::Mock,
}

/// A mock serving an empty directory, and a local file just over one chunk.
fn setup(name: &str) -> Setup {
    let base = std::env::temp_dir().join(format!("wusel-mock-guard-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fixture = base.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    let data: Vec<u8> = (0..CHUNK_SIZE + 1000).map(|i| (i % 251) as u8).collect();
    let source = base.join("source");
    std::fs::write(&source, &data).unwrap();
    let mock = common::Mock::serve(&fixture);
    let dav = WebDavClient::new(
        reqwest::Client::new(),
        &format!("http://{}", mock.addr),
        "alice",
        "pw",
    );
    Setup {
        base,
        fixture,
        source,
        data,
        dav,
        mock,
    }
}

impl Setup {
    async fn upload(&self, target: &str, pre: &Precondition) -> Result<PutResult> {
        self.dav
            .put_chunked(target, &self.source, self.data.len() as u64, pre, None)
            .await
    }

    /// Put a version of the upload's own size on the server and name it.
    async fn existing(&self, target: &str) -> Precondition {
        std::fs::write(self.fixture.join(target), self.old()).unwrap();
        Precondition::Match(self.dav.etag_of(target).await.unwrap().unwrap())
    }

    fn old(&self) -> Vec<u8> {
        vec![b'o'; self.data.len()]
    }

    fn on_server(&self, target: &str) -> Vec<u8> {
        std::fs::read(self.fixture.join(target)).unwrap()
    }

    fn assert_theirs_survived(&self, target: &str) {
        assert!(
            self.on_server(target).iter().all(|b| *b == RACED_BYTE),
            "the other client's version was overwritten"
        );
    }

    fn assert_no_chunks_left(&self) {
        assert_eq!(
            common::staged_uploads(&self.mock.addr),
            0,
            "chunks left on the server"
        );
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.base).ok();
    }
}

#[tokio::test]
async fn a_version_saved_during_the_upload_is_not_overwritten() {
    let s = setup("save");
    // A name that has to be percent-encoded, so the condition is proven to name
    // the same resource as the destination.
    let target = "Büro & Co (1).raced-save.bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await.expect("answered");
    s.assert_theirs_survived(target);
    assert!(matches!(result, PutResult::Conflict));
    s.assert_no_chunks_left();
}

#[tokio::test]
async fn a_file_created_during_the_upload_is_not_overwritten() {
    let s = setup("create");
    let target = "new.raced-save.bin";

    let result = s.upload(target, &Precondition::MustNotExist).await;
    s.assert_theirs_survived(target);
    assert!(matches!(result, Ok(PutResult::Conflict)));
    s.assert_no_chunks_left();
}

/// Not knowing the version we started from is no reason to overwrite one that
/// arrived while we were uploading.
#[tokio::test]
async fn an_upload_of_unknown_base_does_not_overwrite_a_racing_version() {
    let s = setup("unknown");
    let target = "doc.raced-save.bin";
    s.existing(target).await;

    let result = s.upload(target, &Precondition::Unconditional).await;
    s.assert_theirs_survived(target);
    assert!(matches!(result, Ok(PutResult::Conflict)));
}

/// The server answers the condition with a 404 then, not a 412.
#[tokio::test]
async fn a_target_deleted_during_the_upload_is_a_conflict() {
    let s = setup("deleted");
    let target = "doc.raced-delete.bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await;
    assert!(matches!(result, Ok(PutResult::Conflict)));
    s.assert_no_chunks_left();
}

#[tokio::test]
async fn an_undisturbed_upload_replaces_the_version_it_knows() {
    let s = setup("quiet");
    let target = "Büro & Co (2).bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await;
    assert!(matches!(result, Ok(PutResult::Uploaded(Some(_)))));
    assert!(s.on_server(target) == s.data);
    s.assert_no_chunks_left();
}

/// The size was the same before the upload, so it proves nothing.
#[tokio::test]
async fn a_refused_move_over_a_file_of_the_same_size_is_not_a_success() {
    let s = setup("refused");
    let target = "doc.refuse-move.bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await;
    assert!(s.on_server(target) == s.old(), "nothing was assembled");
    assert!(
        matches!(result, Err(Error::HttpStatus { status: 403, .. })),
        "the refusal must surface, or the edit is dropped as uploaded"
    );
}

/// Nor does a new version of our size: it can be somebody else's.
#[tokio::test]
async fn a_refused_move_beside_a_racing_version_is_not_a_success() {
    let s = setup("refused-raced");
    let target = "doc.raced-save.refuse-move.bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await;
    s.assert_theirs_survived(target);
    assert!(matches!(result, Err(Error::HttpStatus { status: 403, .. })));
}

#[tokio::test]
async fn a_mangled_answer_over_a_file_of_the_same_size_is_a_success() {
    let s = setup("mangled");
    let target = "doc.proxy-403.bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await;
    assert!(matches!(result, Ok(PutResult::Uploaded(Some(_)))));
    assert!(s.on_server(target) == s.data);
}

/// An earlier attempt whose assembly landed late looks like this: the server
/// refuses the `MOVE` because of our own bytes, and nothing consumes the chunks.
#[tokio::test]
async fn a_move_refused_over_our_own_bytes_is_a_success_and_leaves_no_chunks() {
    let mut s = setup("own-bytes");
    s.data.fill(RACED_BYTE);
    std::fs::write(&s.source, &s.data).unwrap();
    let target = "doc.raced-save.bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await;
    assert!(matches!(result, Ok(PutResult::Uploaded(Some(_)))));
    assert!(s.on_server(target) == s.data);
    s.assert_no_chunks_left();
}

#[tokio::test]
async fn a_lock_on_a_file_of_the_same_size_is_reported_and_the_retry_lands() {
    let s = setup("locked");
    let target = "doc.locked-once.bin";
    let pre = s.existing(target).await;

    let result = s.upload(target, &pre).await;
    assert!(s.on_server(target) == s.old(), "nothing was assembled");
    assert!(matches!(result, Err(e) if e.is_locked()));
    s.assert_no_chunks_left();

    let result = s.upload(target, &pre).await;
    assert!(matches!(result, Ok(PutResult::Uploaded(Some(_)))));
    assert!(s.on_server(target) == s.data);
}

/// The mock refuses what Nextcloud refuses: `If-Match` on the assembly `MOVE` is
/// evaluated against the marker, so even the destination's right ETag fails.
#[tokio::test]
async fn if_match_on_the_assembly_move_is_refused() {
    let s = setup("ifmatch");
    std::fs::write(s.fixture.join("doc.bin"), b"old").unwrap();
    let etag = s.dav.etag_of("doc.bin").await.unwrap().unwrap();
    let dav = format!("{}/remote.php/dav", s.dav.server_url());
    let uploads = format!("{dav}/uploads/alice/ifmatch");
    let http = reqwest::Client::new();
    let method = |m: &str| reqwest::Method::from_bytes(m.as_bytes()).unwrap();

    http.request(method("MKCOL"), &uploads)
        .send()
        .await
        .unwrap();
    http.put(format!("{uploads}/0000000000000000"))
        .body("new")
        .send()
        .await
        .unwrap();
    let moved = http
        .request(method("MOVE"), format!("{uploads}/.file"))
        .header("Destination", format!("{dav}/files/alice/doc.bin"))
        .header("If-Match", format!("\"{etag}\""))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 412);
    assert_eq!(s.on_server("doc.bin"), b"old");
}
