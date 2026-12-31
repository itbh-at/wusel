// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Lean WebDAV client for Nextcloud.
//!
//! Endpoints under `{server}/remote.php/dav/files/{user}/…`. We use:
//! * `PROPFIND` (depth 1) — list a directory incl. ETag/size/file ID
//! * `GET` with `Range` — load content on-demand (also partially) → hydration
//! * `PUT` / `MKCOL` / `DELETE` / `MOVE` — writing
//! * chunked upload NG (`/dav/uploads`) — large files, one chunk in memory

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use quick_xml::events::Event;
use quick_xml::Reader;
use url::Url;

use crate::model::{Quota, RemoteEntry};
use crate::{Error, Result};

/// Bytes per chunk for chunked upload NG. Bounds memory to one chunk regardless
/// of file size; files larger than this are uploaded in chunks.
pub const CHUNK_SIZE: u64 = 4 * 1024 * 1024;

/// Authenticated WebDAV client, bound to a single user.
#[derive(Clone)]
pub struct WebDavClient {
    http: reqwest::Client,
    /// The instance base, no trailing slash, e.g. `https://cloud.example.org`.
    /// Kept beside the derived DAV `base` so a frontend can build an object's
    /// *web* link (see [`crate::web`]).
    server_url: String,
    /// e.g. `https://cloud.example.org/remote.php/dav/files/alice`
    base: String,
    login_name: String,
    app_password: String,
    /// Where every request outcome is reported, so an outage becomes one
    /// notification instead of a mount that looks hung. `None` in tests and for
    /// callers with no desktop — the client works exactly the same without it.
    health: Option<Arc<crate::health::Reachability>>,
}

impl WebDavClient {
    pub fn new(
        http: reqwest::Client,
        server_url: &str,
        login_name: &str,
        app_password: &str,
    ) -> Self {
        let server_url = server_url.trim_end_matches('/').to_string();
        let base = format!("{server_url}/remote.php/dav/files/{login_name}");
        Self {
            http,
            server_url,
            base,
            login_name: login_name.to_string(),
            app_password: app_password.to_string(),
            health: None,
        }
    }

    /// The instance base URL (no trailing slash), for building an object's web
    /// link with [`crate::web`].
    #[must_use]
    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// Report every request outcome to `health`, so a server that stops
    /// answering becomes a notification the user actually sees (see
    /// [`crate::health`]). Carried into every derived client, so the
    /// hydrator, the revalidator and the syncer all report to the same place.
    #[must_use]
    pub fn with_health(mut self, health: Arc<crate::health::Reachability>) -> Self {
        self.health = Some(health);
        self
    }

    /// A copy of this client that uses a **separate** reqwest client (its own
    /// connection pool), keeping the same server, credentials and base path.
    ///
    /// Required whenever the copy is driven from a *different* tokio runtime: a
    /// single reqwest client shared across runtimes deadlocks, because hyper pins
    /// each pooled connection's driver task to the runtime that created it, and a
    /// request from the other runtime then waits on a task nothing is polling.
    pub fn with_http_client(&self, http: reqwest::Client) -> Self {
        Self {
            http,
            server_url: self.server_url.clone(),
            base: self.base.clone(),
            login_name: self.login_name.clone(),
            app_password: self.app_password.clone(),
            health: self.health.clone(),
        }
    }

    /// Build the DAV path from `dav_user` — the canonical **user id** — while
    /// keeping `login_name` for authentication.
    ///
    /// The login flow only tells us the `loginName` (the credential the user
    /// signed in with, which some providers make an email). That works for Basic
    /// auth and for `/dav/files/<user>/`, but Nextcloud's chunked-upload endpoint
    /// `/dav/uploads/<user>/` insists on the exact user id and answers a login
    /// alias with 403 — sinking every large-file upload. The id is resolved once
    /// (see [`crate::capabilities::whoami`]) and applied here; auth is left on
    /// the login name, which is known to work. A no-op when they are equal.
    #[must_use]
    pub fn with_dav_user(mut self, dav_user: &str) -> Self {
        if dav_user.is_empty() || dav_user == self.login_name {
            return self;
        }
        // `base` is `…/remote.php/dav/files/<login_name>` (built in `new`), and
        // `uploads_url` derives `…/dav/uploads/<same>` from it, so swapping the
        // one segment here fixes both. Only the first occurrence — the path
        // segment — is touched, never a look-alike elsewhere in the URL.
        self.base = self.base.replacen(
            &format!("/dav/files/{}", self.login_name),
            &format!("/dav/files/{dav_user}"),
            1,
        );
        self
    }

    /// Builds the request URL for `path`, percent-encoding each segment (so names
    /// with spaces or Unicode work). `as_dir` appends a trailing slash, the
    /// canonical WebDAV address for a collection.
    fn url_for(&self, path: &str, as_dir: bool) -> Result<Url> {
        let mut url = Url::parse(&self.base)?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| Error::Other("WebDAV base URL cannot be a base".into()))?;
            for seg in path.split('/').filter(|s| !s.is_empty()) {
                segs.push(seg); // percent-encodes the segment
            }
            if as_dir {
                segs.push(""); // trailing slash
            }
        }
        Ok(url)
    }

    /// Send a request (retrying a dropped connection, see [`send_retrying`]) and
    /// report the outcome to the reachability tracker.
    ///
    /// **Every** request goes through here, and that is the point: whether the
    /// server can be reached is a property of the connection, not of any one
    /// operation. One choke point turns it into a fact the engine holds — and
    /// can tell the user once — instead of a warning each call site logs into a
    /// journal nobody reads.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        match send_retrying(req).await {
            Ok(resp) => {
                if let Some(health) = &self.health {
                    // An answer is not automatically good news. A `404` or a
                    // `401` is the server working — it looked, it decided — and
                    // proves it is there. A `5xx` is the server saying it cannot
                    // serve at all: maintenance, a backup window, a proxy with
                    // nothing behind it. Counting that as "reachable" is what
                    // kept a mount silent through an outage in which *every*
                    // request failed.
                    //
                    // `error_for_status_ref` borrows, so the response still goes
                    // to the caller untouched: what a status *means* for the
                    // operation stays the caller's decision, and only what it
                    // means for the server's health is settled here.
                    match resp.error_for_status_ref().err().map(Error::from) {
                        Some(e) if e.is_server_fault() => health.failed(&e),
                        _ => health.ok(),
                    }
                }
                Ok(resp)
            }
            Err(e) => {
                let e = Error::from(e);
                if let Some(health) = &self.health {
                    health.failed(&e);
                }
                Err(e)
            }
        }
    }

    /// Lists a directory (depth 1) and returns its immediate children.
    pub async fn propfind_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        const BODY: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns" xmlns:nc="http://nextcloud.org/ns">
  <d:prop>
    <d:getcontentlength/>
    <d:getlastmodified/>
    <d:getetag/>
    <d:resourcetype/>
    <oc:fileid/>
    <oc:permissions/>
    <nc:mount-type/>
    <nc:is-mount-root/>
  </d:prop>
</d:propfind>"#;

        let resp = self
            .send(
                self.http
                    .request(
                        reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
                        self.url_for(path, true)?,
                    )
                    .basic_auth(&self.login_name, Some(&self.app_password))
                    .header("Depth", "1")
                    .header("Content-Type", "application/xml")
                    .body(BODY),
            )
            .await?
            .error_for_status()?;

        let xml = resp.text().await?;
        let mut entries = parse_multistatus(&xml, &self.base)?;
        // A depth-1 PROPFIND also returns the queried directory itself. For the
        // root it decodes to an empty path and is already dropped; for a
        // subdirectory it comes back as its own path, so drop it explicitly.
        let self_path = path.trim_matches('/');
        entries.retain(|e| e.path != self_path);
        Ok(entries)
    }

    /// The server's current ETag for a single resource, via a Depth-0 PROPFIND.
    ///
    /// Needed after a chunked upload: Nextcloud's chunked-assembly MOVE returns
    /// an ETag in its response that does *not* match the assembled file's real
    /// ETag (a plain PUT's response ETag does match). Recording the MOVE's ETag
    /// would make the *next* conditional upload send a stale `If-Match`, which
    /// the server answers with 412 — read as a conflict, so it parks a
    /// "conflicted copy". Asking the server for the real ETag closes that gap.
    pub async fn etag_of(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .remote_meta(path)
            .await?
            .map(|(_, etag)| etag)
            .filter(|t| !t.is_empty()))
    }

    /// A single resource's `(content-length, ETag)`, via a Depth-0 PROPFIND, or
    /// `None` if it does not exist (404). Absent is an answer, not an error: the
    /// caller uses it to tell "not there" from a transient failure it must retry.
    ///
    /// The two are the first look at whether a chunked upload landed whatever the
    /// MOVE's status code says — see the completion check in
    /// [`put_chunked`](Self::put_chunked).
    pub async fn remote_meta(&self, path: &str) -> Result<Option<(u64, String)>> {
        const BODY: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:getcontentlength/><d:getetag/></d:prop></d:propfind>"#;
        let resp = self
            .send(
                self.http
                    .request(
                        reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
                        self.url_for(path, false)?,
                    )
                    .basic_auth(&self.login_name, Some(&self.app_password))
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml")
                    .body(BODY),
            )
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        let xml = resp.text().await?;
        Ok(parse_multistatus(&xml, &self.base)?
            .into_iter()
            .next()
            .map(|e| (e.size, e.etag)))
    }

    /// The account root's ETag, via a Depth-0 `PROPFIND`, or `None` when the
    /// server sent none.
    ///
    /// Nextcloud propagates a change anywhere in the tree up to the root, and
    /// folds the ETags of mounts (shares, team folders) into their parent's, so
    /// an unchanged root means an unchanged tree. That is what lets the sync
    /// walk stop after this one small request instead of listing the root.
    ///
    /// Not [`etag_of`](Self::etag_of): that goes through `parse_multistatus`,
    /// which drops the requested directory itself — for the root, the only
    /// entry there is.
    pub async fn root_etag(&self) -> Result<Option<String>> {
        const BODY: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:getetag/></d:prop></d:propfind>"#;
        let resp = self
            .send(
                self.http
                    .request(
                        reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
                        self.url_for("", true)?,
                    )
                    .basic_auth(&self.login_name, Some(&self.app_password))
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml")
                    .body(BODY),
            )
            .await?
            .error_for_status()?;
        let xml = resp.text().await?;
        Ok(parse_root_etag(&xml))
    }

    /// The account's storage quota, via a Depth-0 `PROPFIND` on the account
    /// root. See [`Quota`] for how an unusable (unlimited/unknown) server
    /// answer is told apart from a real byte count.
    pub async fn quota(&self) -> Result<Quota> {
        const BODY: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:quota-used-bytes/><d:quota-available-bytes/></d:prop></d:propfind>"#;
        let resp = self
            .send(
                self.http
                    .request(
                        reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
                        self.url_for("", true)?,
                    )
                    .basic_auth(&self.login_name, Some(&self.app_password))
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml")
                    .body(BODY),
            )
            .await?
            .error_for_status()?;
        let xml = resp.text().await?;
        Ok(parse_quota(&xml))
    }

    /// Loads (part of) a file. `range` = (start, len) for a range GET.
    pub async fn get(&self, path: &str, range: Option<(u64, u64)>) -> Result<bytes::Bytes> {
        // A zero-length range has an empty answer by definition — and the header
        // arithmetic below (`start + len - 1`, an *inclusive* end per RFC 9110)
        // would underflow at len 0. Short-circuit without any HTTP request.
        if let Some((_, 0)) = range {
            return Ok(bytes::Bytes::new());
        }
        // PROPFIND and PUT log; GET must too, or the dominant traffic of an
        // online-only VFS — content reads — is invisible in a debug log and the
        // mount looks idle while it hammers the server.
        tracing::debug!(%path, ?range, "GET");
        let mut req = self
            .http
            .get(self.url_for(path, false)?)
            .basic_auth(&self.login_name, Some(&self.app_password));
        if let Some((start, len)) = range {
            req = req.header("Range", format!("bytes={}-{}", start, start + len - 1));
        }
        let resp = self.send(req).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            // Deleted on the server since we last listed it — a distinct, benign
            // signal (the caller prunes the stale node), not a transport failure.
            return Err(Error::NotFound);
        }
        let status = resp.status();
        let body = resp.error_for_status()?.bytes().await?;
        match range {
            // RFC 9110 §14.2: Range is an optional optimisation — a server (or a
            // proxy stripping the header) MAY answer 200 with the FULL body.
            // Serve the requested window out of it locally. Passing the oversized
            // buffer up would make the FUSE layer answer a 128 KiB read with the
            // whole file, which the kernel rejects with EIO — every read of every
            // file then fails ("cat: Input/output error") with nothing in our
            // logs, since from our side the transfer "succeeded".
            Some((start, len)) if status != reqwest::StatusCode::PARTIAL_CONTENT => {
                warn_range_ignored();
                Ok(slice_full_body(body, start, len))
            }
            _ => Ok(body),
        }
    }

    /// Start a full-file `GET` and hand back the response with its body still
    /// unread, so the caller can stream it chunk by chunk into a file (see
    /// [`crate::content`]). This is what makes hydrating a whole file cost **one**
    /// GET instead of one range request per `FETCH_CHUNK`. `NotFound` maps like
    /// [`get`](Self::get); other non-2xx become an error. The caller must still
    /// verify it received the full `size` (a 200 can be truncated) — a truncated
    /// body must never be published as a complete cache blob.
    pub async fn get_streaming(&self, path: &str) -> Result<reqwest::Response> {
        tracing::debug!(%path, "GET (streaming, full file)");
        let req = self
            .http
            .get(self.url_for(path, false)?)
            .basic_auth(&self.login_name, Some(&self.app_password));
        let resp = self.send(req).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::NotFound);
        }
        Ok(resp.error_for_status()?)
    }

    /// Whether the server's content at `path` is byte for byte the file `local`.
    ///
    /// Streamed and compared chunk by chunk, since a large file must not be held
    /// in memory just to be compared. Callers match the sizes first.
    pub async fn has_content_of(&self, path: &str, local: &Path) -> Result<bool> {
        let mut file = std::fs::File::open(local)?;
        let mut resp = self.get_streaming(path).await?;
        let mut mine = Vec::new();
        while let Some(theirs) = resp.chunk().await? {
            mine.resize(theirs.len(), 0);
            if file.read_exact(&mut mine).is_err() || mine[..] != theirs[..] {
                return Ok(false);
            }
        }
        // Their bytes ended; ours must end in the same place.
        Ok(file.read(&mut [0u8; 1])? == 0)
    }

    /// Full-file `GET` that also reports the version it served.
    ///
    /// Separate from [`get`](Self::get) because only one caller needs it: the
    /// 3-way merge, whose result is valid **only** against exactly the "theirs"
    /// it read. Carrying that ETag lets it upload the merge with `If-Match`, so
    /// a server-side change between the read and the write is caught instead of
    /// being overwritten. `None` if the server sends no `ETag` — then the merge
    /// falls back to an unconditional upload, as it always did.
    pub async fn get_with_etag(&self, path: &str) -> Result<(bytes::Bytes, Option<String>)> {
        tracing::debug!(%path, "GET (with ETag)");
        let resp = self
            .send(
                self.http
                    .get(self.url_for(path, false)?)
                    .basic_auth(&self.login_name, Some(&self.app_password)),
            )
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::NotFound);
        }
        let resp = resp.error_for_status()?;
        let etag = etag_from_headers(&resp);
        Ok((resp.bytes().await?, etag))
    }

    // --- Writing (phase 1) --------------------------------------------------

    /// Uploads a whole file with a simple `PUT`. Returns the server's new ETag if
    /// it sends one (Nextcloud does). Chunked upload NG (for large files) is a
    /// later refinement; a plain PUT is correct for any size.
    pub async fn put(&self, path: &str, body: Vec<u8>) -> Result<Option<String>> {
        tracing::debug!(%path, bytes = body.len(), "PUT");
        let resp = self
            .send(
                self.http
                    .put(self.url_for(path, false)?)
                    .basic_auth(&self.login_name, Some(&self.app_password))
                    .body(body),
            )
            .await?
            .error_for_status()?;
        Ok(etag_from_headers(&resp))
    }

    /// Conditional upload: a `PUT` guarded by `pre` (see [`Precondition`]), so
    /// the server rejects it with 412 when its state does not match what we
    /// assumed — our lost-update / conflict signal, mapped to
    /// [`PutResult::Conflict`].
    pub async fn put_conditional(
        &self,
        path: &str,
        body: Vec<u8>,
        pre: &Precondition,
        mtime: Option<i64>,
    ) -> Result<PutResult> {
        tracing::debug!(%path, bytes = body.len(), ?pre, "PUT (conditional)");
        let mut req = self
            .http
            .put(self.url_for(path, false)?)
            .basic_auth(&self.login_name, Some(&self.app_password));
        req = apply_precondition(req, pre);
        if let Some(m) = mtime {
            req = req.header("X-OC-Mtime", m.to_string());
        }
        let resp = self.send(req.body(body)).await?;
        if resp.status() == reqwest::StatusCode::PRECONDITION_FAILED {
            return Ok(PutResult::Conflict);
        }
        Ok(PutResult::Uploaded(etag_from_headers(
            &resp.error_for_status()?,
        )))
    }

    /// Creates a collection (directory) with `MKCOL`.
    ///
    /// Idempotent: a `MKCOL` on a collection that already exists answers `405`
    /// (RFC 4918 — the resource is already there), which is success for us, not a
    /// failure. Creating a directory that exists is a no-op, and treating it as an
    /// error is what wedged a folder the macOS File Provider re-created during a
    /// reimport (it re-runs `create-item` on folders already on the server) — the
    /// failed create left a stuck upload error that only a domain reset cleared.
    ///
    /// `true` when this call created the collection — then it is empty — and
    /// `false` when it was already there, with contents unknown.
    pub async fn mkcol(&self, path: &str) -> Result<bool> {
        tracing::debug!(%path, "MKCOL");
        let resp = self
            .send(
                self.http
                    .request(
                        reqwest::Method::from_bytes(b"MKCOL").unwrap(),
                        self.url_for(path, true)?,
                    )
                    .basic_auth(&self.login_name, Some(&self.app_password)),
            )
            .await?;
        if resp.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Ok(false);
        }
        resp.error_for_status()?;
        Ok(true)
    }

    /// Deletes a file or directory.
    pub async fn delete(&self, path: &str, is_dir: bool) -> Result<()> {
        tracing::debug!(%path, is_dir, "DELETE");
        self.send(
            self.http
                .delete(self.url_for(path, is_dir)?)
                .basic_auth(&self.login_name, Some(&self.app_password)),
        )
        .await?
        .error_for_status()?;
        Ok(())
    }

    /// URL under the chunked-upload endpoint (`/remote.php/dav/uploads/{user}`).
    fn uploads_url(&self, rel: &str) -> Result<Url> {
        let uploads_base = self.base.replacen("/dav/files/", "/dav/uploads/", 1);
        let mut url = Url::parse(&uploads_base)?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| Error::Other("uploads base URL cannot be a base".into()))?;
            for seg in rel.split('/').filter(|s| !s.is_empty()) {
                segs.push(seg);
            }
        }
        Ok(url)
    }

    /// Chunked upload NG: create an upload collection, `PUT` the file in chunks
    /// (named by byte offset so they sort in order), then `MOVE` the `.file`
    /// marker to the target to assemble it. Streams from `source`, so only one
    /// chunk is ever in memory.
    ///
    /// The server checks the precondition when it assembles the file: the transfer
    /// can take minutes, and a version saved meanwhile must not be overwritten.
    /// `If-Match` cannot do that — Nextcloud evaluates it against the assembly
    /// marker, so even a correct one is answered with 412 — but other headers
    /// speak about the destination, see [`guard_destination`]. The pre-flight
    /// PROPFIND is an early exit, so that a conflict which already exists does not
    /// cost the whole transfer first.
    pub async fn put_chunked(
        &self,
        target: &str,
        source: &Path,
        total: u64,
        pre: &Precondition,
        mtime: Option<i64>,
    ) -> Result<PutResult> {
        tracing::debug!(path = %target, bytes = total, ?pre, "PUT (chunked)");

        // Pre-flight precondition check (see the note above). A transient
        // PROPFIND failure propagates as an error so the upload is retried, not
        // mistaken for a conflict.
        //
        // The assembly then asserts what was seen here. With an unknown base that
        // is more than the caller could say, and it protects a version that
        // arrives during the transfer. A target that is gone although the caller
        // knew a version of it is created again.
        let guard = match (pre, self.remote_meta(target).await?) {
            (_, None) => Precondition::MustNotExist,
            (Precondition::MustNotExist, Some(_)) => return Ok(PutResult::Conflict),
            (Precondition::Match(expected), Some((_, current))) => {
                if !current.is_empty() && current != *expected {
                    return Ok(PutResult::Conflict);
                }
                pre.clone()
            }
            (Precondition::Unconditional, Some((_, current))) => {
                Precondition::for_upload(&current, true)
            }
        };

        let id = format!("wusel-{}-{}", std::process::id(), unique_suffix());

        // 1. MKCOL the upload collection. (Nothing to clean up if this fails.)
        self.send(
            self.http
                .request(
                    reqwest::Method::from_bytes(b"MKCOL").unwrap(),
                    self.uploads_url(&id)?,
                )
                .basic_auth(&self.login_name, Some(&self.app_password)),
        )
        .await?
        .error_for_status()?;

        let outcome = self
            .upload_chunks_and_assemble(&id, target, source, total, &guard, mtime)
            .await;
        // A successful MOVE consumes the upload collection server-side. On every
        // other outcome — a failed chunk PUT, a failed MOVE, or a 412 — the
        // collection and its chunks would otherwise linger on the server forever
        // (invisible to the user, but counted against the quota). An upload that
        // counts as landed despite a failed MOVE has cleaned up already.
        if !matches!(outcome, Ok(PutResult::Uploaded(_))) {
            self.discard_upload_collection(&id).await;
        }
        outcome
    }

    /// Steps 2–3 of [`put_chunked`](Self::put_chunked): PUT the chunks, then MOVE
    /// the assembly marker. Split out so the caller can clean up the upload
    /// collection on *any* early `?` return without sprinkling cleanup calls.
    async fn upload_chunks_and_assemble(
        &self,
        id: &str,
        target: &str,
        source: &Path,
        total: u64,
        guard: &Precondition,
        mtime: Option<i64>,
    ) -> Result<PutResult> {
        // 2. PUT each chunk (read locally, so RAM stays at one chunk).
        let mut file = std::fs::File::open(source)?;
        let mut buf = vec![0u8; CHUNK_SIZE as usize];
        let mut offset = 0u64;
        loop {
            let n = read_up_to(&mut file, &mut buf)?;
            if n == 0 {
                break;
            }
            let chunk = self.uploads_url(&format!("{id}/{offset:016}"))?;
            self.send(
                self.http
                    .put(chunk)
                    .basic_auth(&self.login_name, Some(&self.app_password))
                    .body(buf[..n].to_vec()),
            )
            .await?
            .error_for_status()?;
            offset += n as u64;
        }

        // 3. MOVE the assembly marker to the destination, on the condition that
        // the destination is still what `guard` says.
        let dest = self.url_for(target, false)?;
        let mut req = self
            .http
            .request(
                reqwest::Method::from_bytes(b"MOVE").unwrap(),
                self.uploads_url(&format!("{id}/.file"))?,
            )
            .basic_auth(&self.login_name, Some(&self.app_password))
            .header("Destination", dest.as_str())
            .header("OC-Total-Length", total.to_string());
        req = guard_destination(req, &dest, guard);
        if let Some(m) = mtime {
            req = req.header("X-OC-Mtime", m.to_string());
        }
        let moved = self.send(req).await;

        // Trust the assembled file, not only the MOVE's status code. A reverse
        // proxy in front of Nextcloud can answer the long server-side assembly
        // MOVE with an error — a timeout surfaced as 403/5xx, or a WAF — even
        // though Nextcloud finished assembling the file. Believing that error
        // would park a file that actually landed (a red "sync error" on a file
        // the user can see on the server) and, on the next attempt, spawn a
        // "conflicted copy" because the pre-flight now finds it there. So if the
        // MOVE did not cleanly succeed, look at what the target holds now. The
        // size proves nothing: an edit can keep it, and somebody else's version
        // can have it too. Only a version that was not there before and has our
        // bytes is our upload. If the server cannot be asked, that error is
        // returned: the upload may have landed, so it must not count as refused.
        let clean = matches!(&moved, Ok(r) if r.status().is_success());
        if !clean {
            let there = self.remote_meta(target).await?;
            let gone = there.is_none();
            if let Some((size, etag)) = there {
                let unchanged = matches!(guard, Precondition::Match(before) if *before == etag);
                if size == total && !unchanged && self.has_content_of(target, source).await? {
                    tracing::debug!(
                        %target,
                        bytes = total,
                        "chunked MOVE reported an error, but the file assembled in \
                         full — treating as uploaded (a proxy likely mangled the MOVE)"
                    );
                    // The bytes can be from an earlier attempt that was assembled
                    // late; this MOVE was refused then and consumed nothing.
                    self.discard_upload_collection(id).await;
                    return Ok(PutResult::Uploaded(Some(etag).filter(|e| !e.is_empty())));
                }
            }
            // The target is not what `guard` says. sabre/dav answers `If` on a
            // missing resource with 404 instead of 412; a 404 with the target in
            // place is about the upload collection.
            let moved = moved?;
            let refused = match moved.status() {
                reqwest::StatusCode::PRECONDITION_FAILED => true,
                reqwest::StatusCode::NOT_FOUND => gone && matches!(guard, Precondition::Match(_)),
                _ => false,
            };
            if refused {
                return Ok(PutResult::Conflict);
            }
            // The failure was real. Surface it.
            moved.error_for_status()?;
        }
        // Clean MOVE. The MOVE's own ETag header is unreliable on Nextcloud, so
        // read the assembled file's real ETag — it becomes the base the next
        // upload asserts. If that read fails, record none: an unknown base is
        // better than a stale, wrong ETag, which would make the next save a
        // conflict.
        let etag = self.etag_of(target).await.unwrap_or(None);
        Ok(PutResult::Uploaded(etag))
    }

    /// Best-effort removal of an upload collection no MOVE consumed (see
    /// [`put_chunked`](Self::put_chunked)). A failure is only logged, because the
    /// caller must see the upload's outcome, not the cleanup's; a 404 just means
    /// that the MOVE consumed it after all.
    async fn discard_upload_collection(&self, id: &str) {
        if let Err(e) = self.delete_upload_collection(id).await {
            tracing::debug!(%e, upload_id = %id, "could not clean up the upload collection");
        }
    }

    async fn delete_upload_collection(&self, id: &str) -> Result<()> {
        self.send(
            self.http
                .delete(self.uploads_url(id)?)
                .basic_auth(&self.login_name, Some(&self.app_password)),
        )
        .await?
        .error_for_status()?;
        Ok(())
    }

    /// Moves (renames) `from` to `to`. The `Destination` header is the full URL
    /// of the target, per WebDAV.
    pub async fn move_(&self, from: &str, to: &str, is_dir: bool) -> Result<()> {
        tracing::debug!(%from, %to, is_dir, "MOVE");
        let dest = self.url_for(to, is_dir)?;
        self.send(
            self.http
                .request(
                    reqwest::Method::from_bytes(b"MOVE").unwrap(),
                    self.url_for(from, is_dir)?,
                )
                .basic_auth(&self.login_name, Some(&self.app_password))
                .header("Destination", dest.as_str())
                .header("Overwrite", "T"),
        )
        .await?
        .error_for_status()?;
        Ok(())
    }
}

/// Outcome of a conditional upload
/// ([`put_conditional`](WebDavClient::put_conditional) /
/// [`put_chunked`](WebDavClient::put_chunked)).
pub enum PutResult {
    /// Uploaded; carries the server's new ETag if it sent one.
    Uploaded(Option<String>),
    /// The server rejected the upload (412) — the file changed under us, or (for
    /// a create's `If-None-Match: *`) it already exists.
    Conflict,
}

/// What an upload asserts about the server's current state.
///
/// **Why a type and not "the ETag, empty for a create".** These are three
/// genuinely different situations, and one string cannot express them. The empty
/// ETag used to mean *both* "nothing exists there yet" *and* "we do not know the
/// version" — and the latter happens routinely, whenever a `PUT`/`MOVE` answer
/// carries no `ETag` header (some servers and reverse proxies drop it) or a
/// PROPFIND has no `getetag`. Every subsequent save of such a file then sent
/// `If-None-Match: *` against a file that plainly exists, collected a 412, and
/// filed the user's own document away as a conflicted copy — forever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Precondition {
    /// A create: nothing exists server-side yet (the node has no file id). Sends
    /// `If-None-Match: *` (`Overwrite: F` when assembling chunks); a 412 means
    /// someone created the same name on the server first, which we must not
    /// silently clobber.
    MustNotExist,
    /// A known base version. Sends `If-Match: "<etag>"` (`If` with the target's
    /// URL when assembling chunks); a 412 is the lost-update signal — the file
    /// changed under us.
    Match(String),
    /// The file exists server-side, but we do not know its ETag. Neither
    /// precondition would be *true*, so we send none. (A chunked upload looks the
    /// ETag up first and asserts that one.)
    ///
    /// This deliberately trades lost-update protection for not corrupting every
    /// save: the alternative — a precondition we know to be wrong — does not
    /// protect anything, it just guarantees a spurious conflicted copy on every
    /// single save. The window is small (it closes as soon as any PROPFIND
    /// re-learns the ETag) and a real concurrent change is still caught by the
    /// next sync walk; an unusable file is not recoverable at all.
    Unconditional,
}

impl Precondition {
    /// The precondition for uploading a buffer based on `base_etag`, where
    /// `exists_remotely` says whether the node already has a server identity.
    /// The one place that maps our two pieces of knowledge onto the three cases.
    pub fn for_upload(base_etag: &str, exists_remotely: bool) -> Self {
        match (base_etag.is_empty(), exists_remotely) {
            (false, _) => Precondition::Match(base_etag.to_string()),
            (true, false) => Precondition::MustNotExist,
            (true, true) => Precondition::Unconditional,
        }
    }
}

/// Send a request, retrying a bounded number of times on a *transient transport*
/// error — one where no response was received, so re-sending is safe. The classic
/// case is a pooled keep-alive connection the server closed after its
/// KeepAliveTimeout (bare Apache defaults to just 5 s, far under the 60–75 s
/// `tls::client` assumes): reqwest hands back the dead connection's "error sending
/// request …" without the request taking effect, and a fresh attempt gets a new
/// connection. A 4xx/5xx *response* is a real answer, not a transport failure, and
/// is never retried here; nor is a streaming body that cannot be cloned to re-send.
async fn send_retrying(req: reqwest::RequestBuilder) -> reqwest::Result<reqwest::Response> {
    const MAX_ATTEMPTS: u32 = 3;
    for attempt in 1..MAX_ATTEMPTS {
        // Clone before consuming, so the original survives for the next try. A
        // streaming body cannot be cloned (None) — then we cannot retry safely.
        let Some(this) = req.try_clone() else {
            break;
        };
        match this.send().await {
            Ok(resp) => return Ok(resp),
            Err(e) if is_transient(&e) => {
                tracing::debug!(attempt, error = %e, "transient send error — retrying");
                // A brief, growing pause so we do not hammer a server that is
                // momentarily churning connections.
                tokio::time::sleep(std::time::Duration::from_millis(100 * u64::from(attempt)))
                    .await;
            }
            Err(e) => return Err(e),
        }
    }
    // The last attempt (and the only one for a non-cloneable body): surface it.
    req.send().await
}

/// A transport-level failure with no response received — safe to re-send. Excludes
/// response-status errors (a 4xx/5xx is a real answer) and connect *timeouts*
/// (retrying those only stacks the 15 s handshake wait onto a blocked FUSE op).
fn is_transient(e: &reqwest::Error) -> bool {
    (e.is_request() || e.is_connect()) && !e.is_timeout()
}

/// Attach a plain PUT's precondition.
fn apply_precondition(req: reqwest::RequestBuilder, pre: &Precondition) -> reqwest::RequestBuilder {
    match pre {
        Precondition::MustNotExist => req.header(reqwest::header::IF_NONE_MATCH, "*"),
        Precondition::Match(etag) => req.header(reqwest::header::IF_MATCH, format!("\"{etag}\"")),
        // No header at all — see the variant's docs for the tradeoff.
        Precondition::Unconditional => req,
    }
}

/// Attach a precondition about a MOVE's **destination** `dest` — the counterpart
/// of [`apply_precondition`], whose headers speak about the request URL. Two
/// WebDAV headers (RFC 4918 §10.4 and §10.6) speak about the destination:
///
/// * `Overwrite: F` — it must not exist (else 412).
/// * `If: <dest> (["etag"])` — it must be at this version (else 412, or 404 if it
///   is gone). sabre/dav does not recognise the URL without the blank after `>`.
///   The URL is the very string of the `Destination` header, so the server cannot
///   resolve the two differently.
fn guard_destination(
    req: reqwest::RequestBuilder,
    dest: &Url,
    pre: &Precondition,
) -> reqwest::RequestBuilder {
    match pre {
        Precondition::MustNotExist => req.header("Overwrite", "F"),
        Precondition::Match(etag) => req.header("If", format!("<{dest}> ([\"{etag}\"])")),
        Precondition::Unconditional => req,
    }
}

/// Reads up to `buf.len()` bytes, coalescing short reads until the buffer is
/// full or EOF. Returns how many bytes were read (0 = EOF).
fn read_up_to(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// A suffix that makes an upload id unique (no external RNG dependency).
///
/// Two parts, because neither alone is enough: the wall clock separates ids
/// across *runs* (the pid is recycled), and a process-local counter separates
/// them **within** a run — a clock reading is not unique at all, since two calls
/// can land in the same nanosecond, and on a coarse clock routinely do. Two
/// concurrent chunked uploads sharing an upload collection would interleave
/// their chunks into one corrupt file.
fn unique_suffix() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    // Shift the timestamp clear of the counter so the two never collide.
    (nanos << 64) | u128::from(n)
}

/// The requested window out of a full-body (200) response to a range GET, with
/// out-of-bounds ranges clamped (a read past EOF yields an empty buffer).
fn slice_full_body(body: bytes::Bytes, start: u64, len: u64) -> bytes::Bytes {
    let s = usize::try_from(start).unwrap_or(usize::MAX).min(body.len());
    let e = usize::try_from(start.saturating_add(len))
        .unwrap_or(usize::MAX)
        .min(body.len());
    body.slice(s..e)
}

/// Warn once per process that the server ignores Range requests. Worth
/// surfacing — every partial read then transfers the whole file, so the
/// server/proxy config deserves a look — but not worth one line per read.
fn warn_range_ignored() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "server ignored a Range request and sent the full body — serving the requested \
             slice locally; partial reads now transfer whole files, check the server/proxy \
             config (something strips Range or does not implement it)"
        );
    }
}

/// Extracts the `ETag` response header, unquoted, if present.
fn etag_from_headers(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(unquote_etag)
}

/// The bare entity-tag out of an `ETag` field value: strip an optional weak
/// validator prefix (`W/`, RFC 9110 §8.8.3), then the quotes.
///
/// A plain `trim_matches('"')` is wrong for a weak ETag: the leading `W` blocks
/// trimming at the front while the trailing quote is still removed, turning
/// `W/"abc"` into `W/"abc`. That value went back out as
/// `If-Match: "W/"abc"` — malformed, and a guaranteed 412 on every save.
fn unquote_etag(value: &str) -> String {
    let v = value.trim();
    // Nextcloud sends strong ETags, but a proxy in front of it may weaken them,
    // and we must not care either way: the tag we compare is the same.
    let v = v
        .strip_prefix("W/")
        .or_else(|| v.strip_prefix("w/"))
        .unwrap_or(v);
    v.trim_matches('"').to_string()
}

/// Parses a `<d:multistatus>` response into [`RemoteEntry`]s.
///
/// Namespaces are handled in a simplified way (local name after `:`), which is
/// sufficient for Nextcloud's fixed output. `base` serves to make the absolute
/// href path relative to the user root again.
fn parse_multistatus(xml: &str, base: &str) -> Result<Vec<RemoteEntry>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let base_path = base
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(_, p)| format!("/{p}"))
        .unwrap_or_default();

    let mut entries = Vec::new();
    let mut cur = PartialEntry::default();
    let mut text_target: Option<Field> = None;
    let mut in_response = false;

    loop {
        match reader.read_event() {
            Err(e) => return Err(Error::WebDav(e.to_string())),
            Ok(Event::Eof) => break,
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"response" => {
                    in_response = true;
                    cur = PartialEntry::default();
                }
                b"href" => text_target = Some(Field::Href),
                b"getcontentlength" => text_target = Some(Field::Size),
                b"getlastmodified" => text_target = Some(Field::MTime),
                b"getetag" => text_target = Some(Field::ETag),
                b"fileid" => text_target = Some(Field::FileId),
                b"permissions" => text_target = Some(Field::Permissions),
                b"mount-type" => text_target = Some(Field::MountType),
                b"is-mount-root" => text_target = Some(Field::IsMountRoot),
                b"collection" => cur.is_dir = true,
                _ => {}
            },
            // Self-closing elements like `<d:collection/>` arrive as Empty, not Start.
            Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == b"collection" {
                    cur.is_dir = true;
                }
            }
            Ok(Event::Text(t)) => {
                if let Some(field) = text_target.take() {
                    let val = t.unescape().unwrap_or_default().into_owned();
                    cur.set(field, &val);
                }
            }
            Ok(Event::End(e)) => {
                // Any element end disarms a pending text target: an empty
                // property serialized as `<d:getetag></d:getetag>` (Start+End
                // with no Text in between — XML-equivalent to the self-closing
                // form) must not capture the next text node of a *sibling*
                // element (e.g. the `<d:status>` line of a 404 propstat).
                text_target = None;
                if in_response && local_name(e.name().as_ref()) == b"response" {
                    in_response = false;
                    // Take `cur` out via take() so the next
                    // <response> iteration starts with a fresh default.
                    if let Some(entry) = std::mem::take(&mut cur).finish(&base_path) {
                        entries.push(entry);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(entries)
}

/// Parses a quota `PROPFIND` response into a [`Quota`].
///
/// Same event-walking shape as [`parse_multistatus`], simplified: there is
/// only ever one `<d:response>` (Depth 0), and both properties are plain text,
/// so no per-response bookkeeping is needed. A property that is missing,
/// empty, or holds a negative sentinel value all fall through to `Quota`'s
/// defaults — see its docs for why that is the safe reading.
fn parse_quota(xml: &str) -> Quota {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut used = 0u64;
    let mut available = None;
    let mut text_target: Option<bool> = None; // Some(true) = used, Some(false) = available

    loop {
        match reader.read_event() {
            Err(_) | Ok(Event::Eof) => break,
            Ok(Event::Start(e)) => {
                text_target = match local_name(e.name().as_ref()) {
                    b"quota-used-bytes" => Some(true),
                    b"quota-available-bytes" => Some(false),
                    _ => None,
                };
            }
            Ok(Event::Text(t)) => {
                if let Some(is_used) = text_target {
                    // A negative number (Nextcloud's "unlimited"/"not yet
                    // computed" sentinels) does not parse as a `u64` — which is
                    // exactly the fallback we want, without having to guess
                    // which negative value means what.
                    let parsed = t.unescape().ok().and_then(|v| v.parse::<u64>().ok());
                    if is_used {
                        used = parsed.unwrap_or(0);
                    } else {
                        available = parsed;
                    }
                }
            }
            // Same reasoning as `parse_multistatus`: any element end disarms a
            // pending text target, so an empty property never captures a
            // sibling's text.
            Ok(Event::End(_)) => text_target = None,
            _ => {}
        }
    }
    Quota { used, available }
}

/// The first `getetag` in a Depth-0 answer — there is only one resource in it.
/// Empty counts as absent: an empty ETag compares equal to every other empty
/// one and would make "unchanged" the answer to a server that sends none.
fn parse_root_etag(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut in_etag = false;
    loop {
        match reader.read_event() {
            Err(_) | Ok(Event::Eof) => return None,
            Ok(Event::Start(e)) => in_etag = local_name(e.name().as_ref()) == b"getetag",
            Ok(Event::Text(t)) if in_etag => {
                let etag = unquote_etag(&t.unescape().ok()?);
                return (!etag.is_empty()).then_some(etag);
            }
            Ok(Event::End(_)) => in_etag = false,
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Field {
    Href,
    Size,
    MTime,
    ETag,
    FileId,
    Permissions,
    MountType,
    IsMountRoot,
}

#[derive(Default)]
struct PartialEntry {
    href: String,
    size: u64,
    mtime: i64,
    etag: String,
    file_id: Option<u64>,
    permissions: String,
    mount_type: String,
    is_mount_root: bool,
    is_dir: bool,
}

impl PartialEntry {
    fn set(&mut self, field: Field, val: &str) {
        match field {
            Field::Href => self.href = val.to_string(),
            Field::Size => self.size = val.parse().unwrap_or(0),
            Field::MTime => self.mtime = parse_http_date(val),
            // Same unquoting as the response header: a `getetag` may be weak too.
            Field::ETag => self.etag = unquote_etag(val),
            Field::FileId => self.file_id = val.parse().ok(),
            Field::Permissions => self.permissions = val.to_string(),
            Field::MountType => self.mount_type = val.to_string(),
            // Nextcloud sends the boolean as `true`/`false` (captured against
            // 34); `1`/`0` is Sabre's other spelling and is accepted too, so a
            // server or proxy that uses it still marks correctly. Anything else
            // — an older server omitting the property entirely — stays false.
            Field::IsMountRoot => self.is_mount_root = val == "1" || val == "true",
        }
    }

    /// Builds the final entry; the directory itself (href == base) is dropped,
    /// and so is any href that is not genuinely below the user root.
    fn finish(self, base_path: &str) -> Option<RemoteEntry> {
        let decoded = percent_decode(&self.href);
        let rel = strip_base(&decoded, base_path)?;
        let rel = rel.trim_matches('/');
        if rel.is_empty() {
            return None; // the requested directory itself
        }
        Some(RemoteEntry {
            path: rel.to_string(),
            is_dir: self.is_dir,
            size: self.size,
            etag: self.etag,
            mtime: self.mtime,
            file_id: self.file_id,
            permissions: self.permissions,
            mount_type: self.mount_type,
            is_mount_root: self.is_mount_root,
        })
    }
}

/// The part of an href below the user root, or `None` if it is not below it.
///
/// **Component-aware on purpose.** A plain `strip_prefix` matches characters, not
/// path segments: with the base `/remote.php/dav/files/alice`, the href
/// `/remote.php/dav/files/alice2/x` shares the prefix without being inside the
/// account, and blind stripping would invent an entry named `2/x` at the account
/// root. A well-behaved server never sends that — but this parser is deliberately
/// hardened against hostile hrefs, so the remainder must start at a `/` (or be
/// empty, which is the queried directory itself).
///
/// RFC 4918 also permits an href to be a full URI. Nextcloud sends a path, but a
/// proxy may rewrite it; strip an optional `scheme://authority` first, so such a
/// listing still resolves instead of collapsing to "no children" (which a
/// reconcile would faithfully mirror as "everything was deleted").
fn strip_base<'a>(href: &'a str, base_path: &str) -> Option<&'a str> {
    let path = match href.split_once("://") {
        Some((_scheme, rest)) => rest.find('/').map(|i| &rest[i..]).unwrap_or("/"),
        None => href,
    };
    let rest = path.strip_prefix(base_path)?;
    if rest.is_empty() || rest.starts_with('/') {
        Some(rest)
    } else {
        None
    }
}

/// Removes an `ns:` prefix and returns the local element name.
fn local_name(name: &[u8]) -> &[u8] {
    match name.iter().position(|&b| b == b':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

/// Minimal percent-decode for href paths (enough for file names).
fn percent_decode(s: &str) -> String {
    // Work on raw bytes throughout: slicing the `&str` for the two hex digits
    // would panic if a `%` is followed within two bytes by a multi-byte UTF-8
    // character (`%aä`) — servers percent-encode hrefs, but a broken or
    // malicious one must not be able to crash the client.
    fn hex_val(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|v| v as u8)
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses an RFC-1123 / IMF-fixdate (`getlastmodified`) into Unix seconds.
///
/// WebDAV `getlastmodified` is always GMT in the fixed form
/// `Wed, 21 Jul 2026 18:00:00 GMT`. We parse just that shape (no external time
/// crate) and return `0` on anything unexpected, so a odd value can never fail a
/// listing.
fn parse_http_date(s: &str) -> i64 {
    // Fields: ["Wed,", "21", "Jul", "2026", "18:00:00", "GMT"]
    let mut it = s.split_whitespace();
    let (_wday, day, mon, year, time) =
        match (it.next(), it.next(), it.next(), it.next(), it.next()) {
            (Some(w), Some(d), Some(m), Some(y), Some(t)) => (w, d, m, y, t),
            _ => return 0,
        };
    let (day, year) = match (day.parse::<i64>(), year.parse::<i64>()) {
        (Ok(d), Ok(y)) => (d, y),
        _ => return 0,
    };
    let month = match month_num(mon) {
        Some(m) => m,
        None => return 0,
    };
    let mut hms = time.split(':');
    let (h, mi, sec) = match (hms.next(), hms.next(), hms.next()) {
        (Some(h), Some(m), Some(s)) => (h, m, s),
        _ => return 0,
    };
    let (h, mi, sec) = match (h.parse::<i64>(), mi.parse::<i64>(), sec.parse::<i64>()) {
        (Ok(h), Ok(m), Ok(s)) => (h, m, s),
        _ => return 0,
    };
    days_from_civil(year, month, day) * 86_400 + h * 3_600 + mi * 60 + sec
}

/// Three-letter English month name → 1..=12.
fn month_num(m: &str) -> Option<i64> {
    Some(match m {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

/// Days since 1970-01-01 for a civil (proleptic Gregorian) date. Howard
/// Hinnant's `days_from_civil` — exact integer arithmetic, no time crate.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat><d:prop>
      <d:resourcetype><d:collection/></d:resourcetype>
      <d:getetag>"root123"</d:getetag>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Notes.txt</d:href>
    <d:propstat><d:prop>
      <d:getcontentlength>2048</d:getcontentlength>
      <d:getlastmodified>Fri, 13 Feb 2009 23:31:30 GMT</d:getlastmodified>
      <d:getetag>"abc"</d:getetag>
      <oc:fileid>42</oc:fileid>
      <oc:permissions>RGDNVW</oc:permissions>
      <d:resourcetype/>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Sub%20Folder/</d:href>
    <d:propstat><d:prop>
      <d:resourcetype><d:collection/></d:resourcetype>
      <d:getetag>"def"</d:getetag>
      <oc:fileid>7</oc:fileid>
    </d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;

    /// A listing containing a Team/Group folder, a received share, and a plain
    /// folder — shaped the way Nextcloud answers, with `nc:mount-type` set on
    /// the mount's contents as well as on its root. `is-mount-root` appears in
    /// both spellings the parser accepts: `true`/`false` (what Nextcloud 34
    /// actually sends, captured live) on the group folder, and `1` on the share
    /// (Sabre's other form), so neither branch goes untested.
    const MOUNTS: &str = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns" xmlns:nc="http://nextcloud.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/Team/</d:href>
    <d:propstat><d:prop>
      <d:resourcetype><d:collection/></d:resourcetype>
      <oc:permissions>MRGDNVCK</oc:permissions>
      <nc:mount-type>group</nc:mount-type>
      <nc:is-mount-root>true</nc:is-mount-root>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Team/Inside/</d:href>
    <d:propstat><d:prop>
      <d:resourcetype><d:collection/></d:resourcetype>
      <nc:mount-type>group</nc:mount-type>
      <nc:is-mount-root>false</nc:is-mount-root>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/FromBob/</d:href>
    <d:propstat><d:prop>
      <d:resourcetype><d:collection/></d:resourcetype>
      <oc:permissions>SRGDNVCK</oc:permissions>
      <nc:mount-type>shared</nc:mount-type>
      <nc:is-mount-root>1</nc:is-mount-root>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Plain/</d:href>
    <d:propstat><d:prop>
      <d:resourcetype><d:collection/></d:resourcetype>
      <oc:permissions>RGDNVCK</oc:permissions>
      <nc:mount-type></nc:mount-type>
    </d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;

    #[test]
    fn only_the_root_of_a_group_folder_is_marked() {
        let entries = parse_multistatus(
            MOUNTS,
            "https://cloud.example.org/remote.php/dav/files/alice",
        )
        .expect("parse");
        let by_path = |p: &str| {
            entries
                .iter()
                .find(|e| e.path == p)
                .unwrap_or_else(|| panic!("no entry for {p}"))
        };

        let team = by_path("Team");
        assert_eq!(team.mount_type, "group");
        assert!(team.is_mount_root);
        assert!(crate::model::is_group_folder_root(
            &team.mount_type,
            team.is_mount_root
        ));

        // Everything *inside* carries the same mount-type — which is exactly
        // why `is-mount-root` decides, or the whole subtree would be marked.
        let inside = by_path("Team/Inside");
        assert_eq!(inside.mount_type, "group");
        assert!(!inside.is_mount_root);
        assert!(!crate::model::is_group_folder_root(
            &inside.mount_type,
            inside.is_mount_root
        ));

        // A received share is a mount root too, but not a group folder.
        let shared = by_path("FromBob");
        assert!(shared.is_mount_root);
        assert!(!crate::model::is_group_folder_root(
            &shared.mount_type,
            shared.is_mount_root
        ));

        let plain = by_path("Plain");
        assert_eq!(plain.mount_type, "");
        assert!(!plain.is_mount_root);
    }

    #[test]
    fn a_server_without_the_properties_marks_nothing() {
        // SAMPLE predates both properties — an older Nextcloud, or one that
        // simply did not answer them. Nothing may be marked on a guess.
        let entries = parse_multistatus(
            SAMPLE,
            "https://cloud.example.org/remote.php/dav/files/alice",
        )
        .expect("parse");
        assert!(!entries.is_empty());
        for e in &entries {
            assert_eq!(e.mount_type, "");
            assert!(!e.is_mount_root);
            assert!(!crate::model::is_group_folder_root(
                &e.mount_type,
                e.is_mount_root
            ));
        }
    }

    #[test]
    fn percent_decode_survives_multibyte_after_percent() {
        // A `%` followed within two bytes by a multi-byte UTF-8 character used
        // to byte-slice the &str mid-character and panic.
        assert_eq!(percent_decode("%aä"), "%aä");
        assert_eq!(percent_decode("%ä"), "%ä");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("Sub%20Folder"), "Sub Folder");
        assert_eq!(percent_decode("f%C3%BCr"), "für");
    }

    #[test]
    fn empty_properties_do_not_capture_sibling_text() {
        // A 404 propstat serializing an empty property as
        // `<d:getetag></d:getetag>` (Start+End with no text — XML-equivalent to
        // the self-closing form) must not write the following `<d:status>`
        // text into the still-armed field.
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/Notes.txt</d:href>
    <d:propstat>
      <d:prop><d:getetag>"abc"</d:getetag></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
    <d:propstat>
      <d:prop><d:getetag></d:getetag></d:prop>
      <d:status>HTTP/1.1 404 Not Found</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
        let base = "https://cloud.example.org/remote.php/dav/files/alice";
        let entries = parse_multistatus(xml, base).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].etag, "abc",
            "status text must not leak into the etag"
        );
    }

    #[test]
    fn root_etag_is_read_from_the_depth_0_answer() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat><d:prop><d:getetag>&quot;6ab93f65700ab&quot;</d:getetag></d:prop>
    <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#;
        assert_eq!(parse_root_etag(xml).as_deref(), Some("6ab93f65700ab"));
    }

    #[test]
    fn a_missing_or_empty_root_etag_is_none() {
        // `None` makes the syncer walk: "unknown" must never read as "unchanged".
        let empty = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop>
<d:getetag></d:getetag><d:quota-used-bytes>5</d:quota-used-bytes>
</d:prop></d:propstat></d:response></d:multistatus>"#;
        assert_eq!(parse_root_etag(empty), None);
        let absent = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop>
<d:quota-used-bytes>5</d:quota-used-bytes></d:prop></d:propstat></d:response></d:multistatus>"#;
        assert_eq!(parse_root_etag(absent), None);
    }

    #[test]
    fn quota_parses_real_numbers() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat><d:prop>
      <d:quota-used-bytes>123456</d:quota-used-bytes>
      <d:quota-available-bytes>987654321</d:quota-available-bytes>
    </d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;
        let quota = parse_quota(xml);
        assert_eq!(quota.used, 123_456);
        assert_eq!(quota.available, Some(987_654_321));
    }

    #[test]
    fn quota_treats_a_negative_available_as_unusable() {
        // Nextcloud's "unlimited" and "not yet computed" sentinels are negative
        // numbers, not an omitted property.
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat><d:prop>
      <d:quota-used-bytes>123456</d:quota-used-bytes>
      <d:quota-available-bytes>-3</d:quota-available-bytes>
    </d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;
        let quota = parse_quota(xml);
        assert_eq!(quota.used, 123_456);
        assert_eq!(quota.available, None);
    }

    #[test]
    fn quota_defaults_when_the_server_has_no_such_property() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat><d:prop/></d:propstat>
  </d:response>
</d:multistatus>"#;
        let quota = parse_quota(xml);
        assert_eq!(quota.used, 0);
        assert_eq!(quota.available, None);
    }

    #[test]
    fn etags_are_unquoted_including_weak_ones() {
        // Strong, the common case.
        assert_eq!(unquote_etag("\"abc\""), "abc");
        // Weak: `trim_matches('"')` used to leave `W/"abc`, which then went out
        // as the malformed `If-Match: "W/"abc"` — a guaranteed 412.
        assert_eq!(unquote_etag("W/\"abc\""), "abc");
        assert_eq!(unquote_etag("w/\"abc\""), "abc");
        // Unquoted (sloppy servers) and whitespace-padded values still work.
        assert_eq!(unquote_etag("abc"), "abc");
        assert_eq!(unquote_etag("  \"abc\"  "), "abc");
        assert_eq!(unquote_etag("W/abc"), "abc");
        // Degenerate input must not panic.
        assert_eq!(unquote_etag(""), "");
        assert_eq!(unquote_etag("\"\""), "");
    }

    #[test]
    fn precondition_distinguishes_create_from_an_unknown_version() {
        // A known base version → conditional on exactly that version.
        assert_eq!(
            Precondition::for_upload("abc", true),
            Precondition::Match("abc".into())
        );
        // No ETag and no server identity → a real create.
        assert_eq!(
            Precondition::for_upload("", false),
            Precondition::MustNotExist
        );
        // No ETag but the file exists server-side → neither precondition is
        // true. Asserting "must not exist" here is the regression that buried
        // every save under a conflicted copy.
        assert_eq!(
            Precondition::for_upload("", true),
            Precondition::Unconditional
        );
    }

    #[test]
    fn slice_full_body_clamps_to_the_requested_window() {
        let body = bytes::Bytes::from_static(b"0123456789");
        // Middle window.
        assert_eq!(slice_full_body(body.clone(), 2, 3).as_ref(), b"234");
        // Window reaching past EOF is clamped.
        assert_eq!(slice_full_body(body.clone(), 8, 100).as_ref(), b"89");
        // Start past EOF yields an empty read (EOF), not a panic.
        assert!(slice_full_body(body.clone(), 100, 10).is_empty());
        // Whole file.
        assert_eq!(slice_full_body(body, 0, 10).as_ref(), b"0123456789");
    }

    #[test]
    fn parses_children_excluding_self() {
        let base = "https://cloud.example.org/remote.php/dav/files/alice";
        let entries = parse_multistatus(SAMPLE, base).unwrap();
        assert_eq!(
            entries.len(),
            2,
            "the directory itself must not be included"
        );

        let file = &entries[0];
        assert_eq!(file.path, "Notes.txt");
        assert!(!file.is_dir);
        assert_eq!(file.size, 2048);
        assert_eq!(file.etag, "abc");
        assert_eq!(file.file_id, Some(42));
        assert_eq!(file.mtime, 1_234_567_890, "getlastmodified must be parsed");
        assert_eq!(
            file.permissions, "RGDNVW",
            "oc:permissions must be captured"
        );

        let dir = &entries[1];
        assert_eq!(dir.path, "Sub Folder", "percent decoding must take effect");
        assert!(dir.is_dir);
    }

    #[test]
    fn hrefs_outside_the_user_root_are_rejected() {
        // The parser is hardened against hostile hrefs, and a raw string prefix
        // is not: for the base `…/files/alice`, `…/files/alice2/x` shares the
        // prefix without being below it. Stripping it blindly yields the entry
        // path `2/x` — a phantom file at the account root.
        let base = "https://cloud.example.org/remote.php/dav/files/alice";
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/remote.php/dav/files/alice2/x</d:href>
    <d:propstat><d:prop><d:getetag>"a"</d:getetag></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Notes.txt</d:href>
    <d:propstat><d:prop><d:getetag>"b"</d:getetag></d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;
        let entries = parse_multistatus(xml, base).unwrap();
        assert_eq!(
            entries.len(),
            1,
            "only the href genuinely below the user root survives: {entries:?}"
        );
        assert_eq!(entries[0].path, "Notes.txt");
    }

    #[test]
    fn absolute_hrefs_are_made_relative_to_the_user_root() {
        // RFC 4918 allows an href to be a full URI. Nextcloud sends a path, but
        // a proxy may not — and the component check must not turn such a listing
        // into an empty directory (which reconcile would mirror as "all gone").
        let base = "https://cloud.example.org/remote.php/dav/files/alice";
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>https://cloud.example.org/remote.php/dav/files/alice/Notes.txt</d:href>
    <d:propstat><d:prop><d:getetag>"b"</d:getetag></d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;
        let entries = parse_multistatus(xml, base).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "Notes.txt");
    }

    #[test]
    fn upload_ids_are_unique_within_the_process() {
        // The suffix guards against two concurrent chunked uploads sharing an
        // upload collection. A wall-clock reading alone does not: two calls can
        // land in the same nanosecond (or on a clock with coarser resolution).
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            assert!(
                seen.insert(unique_suffix()),
                "unique_suffix repeated itself"
            );
        }
    }

    #[test]
    fn parses_rfc1123_dates() {
        // Classic reference instant.
        assert_eq!(
            parse_http_date("Fri, 13 Feb 2009 23:31:30 GMT"),
            1_234_567_890
        );
        // The Unix epoch itself.
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), 0);
        // A leap day, to exercise the civil-date maths.
        assert_eq!(
            parse_http_date("Sat, 29 Feb 2020 00:00:00 GMT"),
            1_582_934_400
        );
        // Malformed input degrades to 0, never panics.
        assert_eq!(parse_http_date("not a date"), 0);
        assert_eq!(parse_http_date(""), 0);
    }

    #[test]
    fn url_for_percent_encodes_segments() {
        let dav = WebDavClient::new(
            reqwest::Client::new(),
            "https://cloud.example.org",
            "alice",
            "pw",
        );
        // A file with a space in a parent segment.
        let file = dav.url_for("Sub Folder/notes.txt", false).unwrap();
        assert_eq!(
            file.as_str(),
            "https://cloud.example.org/remote.php/dav/files/alice/Sub%20Folder/notes.txt"
        );
        assert!(
            !file.as_str().contains(' '),
            "no literal space may reach the wire"
        );

        // A directory gets the trailing slash of a collection.
        let dir = dav.url_for("Sub Folder", true).unwrap();
        assert_eq!(
            dir.as_str(),
            "https://cloud.example.org/remote.php/dav/files/alice/Sub%20Folder/"
        );
    }

    #[test]
    fn with_dav_user_swaps_the_path_segment_but_not_the_login() {
        // Logged in with an email; the canonical user id is different.
        let dav = WebDavClient::new(
            reqwest::Client::new(),
            "https://collab.example.org",
            "alex@example.org",
            "pw",
        )
        .with_dav_user("apawle");

        // Both files and uploads address the user id now — the uploads one being
        // the whole point (it 403s on the login alias).
        assert_eq!(
            dav.url_for("big.bin", false).unwrap().as_str(),
            "https://collab.example.org/remote.php/dav/files/apawle/big.bin"
        );
        assert_eq!(
            dav.uploads_url("id-1/.file").unwrap().as_str(),
            "https://collab.example.org/remote.php/dav/uploads/apawle/id-1/.file"
        );
        // Auth is left on the login name the app password was issued for.
        assert_eq!(dav.login_name, "alex@example.org");
    }

    #[test]
    fn with_dav_user_is_a_noop_when_equal_or_empty() {
        for user in ["alice", ""] {
            let dav = WebDavClient::new(reqwest::Client::new(), "https://x.org", "alice", "pw")
                .with_dav_user(user);
            assert_eq!(
                dav.url_for("f", false).unwrap().as_str(),
                "https://x.org/remote.php/dav/files/alice/f"
            );
        }
    }
}
