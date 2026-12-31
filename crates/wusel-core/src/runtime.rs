// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! The execution substrate: the deciding thread, and the pools it hands work to.
//!
//! [`wusel_fsm`] says *what* should happen; this module is where it happens.
//! The shape is the one the concurrency design argues for:
//!
//! * one **deciding thread** owning the machine. It decides and nothing else —
//!   it holds no connection and opens no file, which the crate boundary of
//!   `wusel-fsm` already guarantees rather than merely asks for.
//! * **N database readers**, each with its own connection. WAL allows many
//!   readers alongside one writer, and the common operations are reads, so a
//!   metadata lookup must not queue behind a write that a virus scanner is
//!   holding up. `tests/db_concurrency.rs` is that claim, made falsifiable.
//! * **one database writer**, also with its own connection, so writes serialise
//!   in one place rather than by luck.
//! * **network and file pools**, where blocking is the job rather than a
//!   problem.
//!
//! What this replaces is a single owner thread that held the whole engine and
//! ran each operation to completion. That removed a lock; it did not remove the
//! serialisation, and one slow filesystem still stalled every callback.
//!
//! Every worker has the same capabilities. Which pool a job goes to is decided
//! by [`wusel_fsm::Job::executor`] and expresses how it is expected to block —
//! not what it is allowed to touch.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use wusel_fsm::{
    Action, Buffer, Completion, Executor, Failure, Job, Machine, NodeFacts, ObjectId, Outcome,
    Request, RequestId,
};

use crate::content::ContentSource;
use crate::provider::{
    child_path, read_range_from_scratch, run_conflict_resolution, run_refresh_beside,
    run_reload_dir, FileState, FolderState, Invalidation, WriteContext,
};

use crate::state::{NodeRow, StateDb};

/// What reaches the deciding thread.
enum Event {
    Request(Request),
    /// Nobody is waiting for this request any more.
    Abandon(RequestId),
    Completed {
        object: ObjectId,
        completion: Completion,
        /// What the step produced. Carried beside the completion rather than
        /// inside it: the machine decides, and a result is not a decision.
        payload: Payload,
    },
    /// A background refresh finished. Carries no result — it is only how the
    /// decider learns that this object may be refreshed again.
    Refreshed {
        object: ObjectId,
    },
    /// A read-only metadata job that ran beside a busy object finished. It
    /// carries its own request and payload rather than routing through the
    /// object-keyed path, because the object may be busy with an upload whose
    /// answer and payload are unrelated to this read's.
    CompletedBeside {
        request: RequestId,
        completion: Completion,
        payload: Payload,
    },
    /// Recover an upload a crash or a transient failure left owed: seed the
    /// buffer if the registry lost it (after a restart it is empty, but the
    /// buffer file and the durable record survive), then publish. Carries the
    /// precondition from the record so a resumed upload stays conditional.
    ResumeUpload {
        object: ObjectId,
        base_etag: String,
        mtime: Option<i64>,
    },
    /// Someone asked what the decider is doing. It answers on the channel with
    /// its own part of a diagnostics snapshot and carries on. Because it is an
    /// ordinary event, the decider stays the sole owner of the machine — no lock,
    /// no shared state — and answering it is proof the decider is *not* wedged.
    Diag(Sender<DeciderDiag>),
    Stop,
}

/// The decider's own contribution to a diagnostics snapshot: what the state
/// machine is doing, and how many background refreshes are in flight.
pub struct DeciderDiag {
    pub machine: wusel_fsm::MachineSnapshot,
    pub refreshing: usize,
}

/// How many threads each pool runs. Reported so a support bundle shows whether
/// the mount is running one dispatch thread or several.
#[derive(Debug, Clone, Copy)]
pub struct PoolSizes {
    pub db_readers: usize,
    pub net: usize,
    pub file: usize,
}

/// A read-only picture of the running substrate, for diagnostics.
///
/// The engine half of what `wusel doctor` reports: the machine's occupancy (see
/// [`wusel_fsm::MachineSnapshot`]), the number of background refreshes running,
/// and the pool sizes. Name-free, like the machine snapshot it wraps.
#[derive(Debug, Clone)]
pub struct SubstrateSnapshot {
    pub machine: wusel_fsm::MachineSnapshot,
    pub refreshing: usize,
    pub pools: PoolSizes,
    /// File ids of whole-file hydrations running right now. Not the decider's to
    /// know — a hydration never becomes a flow — so it is read straight from the
    /// content source; see [`ContentSource::hydrating`].
    pub hydrating: Vec<u64>,
}

/// A cloneable, `Send` handle for taking diagnostics snapshots of a running
/// substrate. Just a channel sender and the pool sizes, so it can be handed to
/// the diagnostics socket thread after the substrate itself has moved into the
/// FUSE session.
#[derive(Clone)]
pub struct DiagHandle {
    to_fsm: Sender<Event>,
    pools: PoolSizes,
    /// Asked directly for its running hydrations, rather than through the
    /// decider: the decider does not know about them (they never become flows),
    /// and a snapshot has no business adding work to the one thread whose
    /// promptness it is trying to measure.
    content: Arc<dyn ContentSource>,
}

impl DiagHandle {
    /// Ask the decider for a snapshot and merge in the pool sizes.
    ///
    /// The request is an ordinary event the decider answers between other work,
    /// which keeps it the sole owner of the machine — no lock — and makes the
    /// answer itself proof the decider is not wedged. The wait is two seconds,
    /// not forever: a decider that ever did wedge becomes the diagnosis rather
    /// than a second hang. (No known failure wedges it — a stalled mount is
    /// unanswered kernel reads while the decider sits idle.)
    ///
    /// # Errors
    /// If the substrate has stopped, or the decider does not answer in time.
    pub fn snapshot(&self) -> crate::Result<SubstrateSnapshot> {
        let (tx, rx) = channel::<DeciderDiag>();
        self.to_fsm
            .send(Event::Diag(tx))
            .map_err(|_| crate::Error::Other("the decider is gone".into()))?;
        let diag = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|_| crate::Error::Other("the decider did not answer in time".into()))?;
        Ok(SubstrateSnapshot {
            machine: diag.machine,
            refreshing: diag.refreshing,
            pools: self.pools,
            hydrating: self.content.hydrating(),
        })
    }
}

/// Where an answer goes when the frontend that owns the substrate does not hold
/// its request id — the *other* frontend riding the same engine.
///
/// One substrate can carry two frontends (a FUSE mount and the IPC socket a file
/// manager queries). Both mint ids from one [`SubmitHandle`], so every id belongs
/// to exactly one of them, and the owner's reply pump completes what is its own
/// and hands the rest here. Per id rather than per [`Answered`], because one
/// answer can carry several: a second reader joining a running transfer may well
/// be the other frontend.
pub type AnswerRoute = Arc<dyn Fn(RequestId, &Answered) + Send + Sync>;

/// A cloneable, `Send + Sync` handle onto a running substrate's request path:
/// mint an id, submit, abandon. Everything a frontend needs to ask the engine
/// something, and nothing that owns the engine's lifetime — the same split
/// [`DiagHandle`] makes for diagnostics.
///
/// It exists because one substrate serves **two** frontends at once: the FUSE
/// mount and the IPC socket a file manager queries. The [`Substrate`] itself
/// moves into the FUSE session and cannot be shared; this can.
///
/// The id allocator rides along deliberately, rather than each frontend keeping
/// its own counter. Two counters over one answer stream would hand out the same
/// number twice, and an answer would go to whichever frontend held that id first
/// — one caller's directory listing surfacing as another's file read. One
/// allocator makes that unrepresentable.
#[derive(Clone)]
pub struct SubmitHandle {
    to_fsm: Sender<Event>,
    inbox: Inbox,
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

impl SubmitHandle {
    /// The next request id on this substrate, unique across every frontend
    /// sharing it.
    #[must_use]
    pub fn next_request_id(&self) -> RequestId {
        RequestId(
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Hand a request to the deciding thread. See [`Substrate::submit`].
    ///
    /// # Errors
    /// If the substrate has stopped.
    pub fn submit(&self, request: Request) -> crate::Result<()> {
        self.to_fsm
            .send(Event::Request(request))
            .map_err(|_| crate::Error::Other("the decider is gone".into()))
    }

    /// Hand a request that carries bytes. See [`Substrate::submit_write`].
    ///
    /// # Errors
    /// If the substrate has stopped.
    pub fn submit_write(&self, request: Request, data: Vec<u8>) -> crate::Result<()> {
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(request.object)
            .or_default()
            .push_back(data);
        self.submit(request)
    }

    /// Give up on a request. See [`Substrate::abandon`].
    ///
    /// # Errors
    /// If the substrate has stopped.
    pub fn abandon(&self, request: RequestId) -> crate::Result<()> {
        self.to_fsm
            .send(Event::Abandon(request))
            .map_err(|_| crate::Error::Other("the decider is gone".into()))
    }
}

/// What a step produced, on its way to whoever is waiting.
///
/// Kept beside the machine rather than inside it: results are not decisions,
/// and a mechanism that must stay portable has no business carrying one
/// frontend's reply shapes. The variants are exactly what an operation can
/// hand back — nothing speculative.
#[derive(Debug, Clone, Default)]
pub enum Payload {
    /// The operation has nothing to return but its success.
    #[default]
    None,
    /// Content, for a read.
    Bytes(Vec<u8>),
    /// One object's row, for an attribute lookup.
    Node(Box<NodeRow>),
    /// A directory's children.
    Entries(Vec<NodeRow>),
    /// How many bytes a write accepted.
    Written(u32),
    /// What an OS integration should draw for this object: its sync state,
    /// plus whether the object is the root of a Team/Group folder.
    ///
    /// The two ride together because they come from the same database read.
    /// They are separate axes — a group folder is still online-only or cached
    /// like anything else — so they are separate attributes at the surface,
    /// not one conflated value.
    ///
    /// The state is optional: a directory has no content of its own and so no
    /// emblem, yet it can still be a group-folder root. Keeping the state an
    /// `Option` lets that kind travel even when there is no state to report —
    /// see [`Self::read_state`].
    ///
    /// `folder` is that directory's own, folded state ([`FolderState`]): set
    /// only for an unpinned directory, and only when the bounded walk could
    /// decide it.
    State {
        state: Option<FileState>,
        folder: Option<FolderState>,
        group_root: bool,
    },
}

/// A finished request, on its way back to whoever asked.
#[derive(Debug)]
pub struct Answered {
    pub requests: Vec<RequestId>,
    pub outcome: Outcome,
    pub payload: Payload,
}

/// What a worker needs to carry out a job.
///
/// Everything here is shareable by construction — an `Arc` or a per-thread
/// connection — which is what makes several workers possible at all.
pub struct Context {
    /// Where the state database lives, so each worker can open its own
    /// connection to it rather than share one.
    pub db_path: PathBuf,
    /// Content delivery. Already `Send + Sync` by contract, because the caching
    /// decorator's single-flight coordination relies on it.
    pub content: Arc<dyn ContentSource>,
    /// Where write buffers live, so the file pool can serve a range out of one.
    pub scratch_dir: PathBuf,
    /// The user's "keep this offline" list, shared with the Provider rather than
    /// re-read per worker: it lives in a file now, and one cache for the process
    /// is both faster and impossible to disagree with itself.
    pub pins: Arc<crate::pins::Pins>,
    /// What to serve when an outdated pinned file is opened.
    pub open_pinned: crate::config::OpenPinned,
    /// Whether the connection costs money, cached — see [`Metered`].
    pub metered: Arc<Metered>,
    /// Names that never reach the server — editor swap files, office locks.
    pub ignore_patterns: Vec<String>,
    /// Re-list a directory whose last listing is older than this.
    pub revalidate_secs: u64,
    /// Rate limit for push-triggered re-lists.
    pub push_floor_secs: u64,
    /// Unix seconds of the last push signal; a listing at or before it is stale
    /// however young it is.
    pub invalidate_after: Arc<std::sync::atomic::AtomicI64>,
    /// Whether `flush` returns before the upload (asynchronous write-back, the
    /// default) or waits for it (`[sync] upload = sync`).
    pub async_upload: bool,
    /// Whether the uploader keeps a **standing retry loop** after its start-up
    /// reconciliation pass, instead of making the one pass and stopping.
    ///
    /// Defaults to [`Self::async_upload`]: asynchronous write-back has owed
    /// uploads to chase, synchronous write-back normally does not. But a
    /// synchronous frontend that *parks a row retriably* — the macOS File
    /// Provider, whose `publish` fails with `locked` on a `423` and leaves the
    /// record behind — needs the loop too, or nothing revisits that row until the
    /// process restarts. Such a frontend sets this `true` while keeping
    /// `async_upload` `false`.
    pub retry_in_background: bool,
    /// The shareable half of the engine's write path — the WebDAV client, the
    /// runtime, the desktop channel. `None` leaves the network steps unwired,
    /// which is what the substrate-level tests use.
    pub write: Option<WriteContext>,
    /// Real storage quota for `statfs`, refreshed in the background — see
    /// [`QuotaCache`]. `None` in the substrate-level tests, for the same
    /// reason `write` is: there is no WebDAV client to ask.
    pub quota: Option<Arc<QuotaCache>>,
}

/// How many threads each pool gets.
#[derive(Debug, Clone, Copy)]
pub struct Pools {
    pub db_readers: usize,
    pub net: usize,
    pub file: usize,
}

impl Default for Pools {
    fn default() -> Self {
        Self {
            db_readers: 2,
            net: 4,
            file: 2,
        }
    }
}

/// Bytes a write brought with it, waiting for the step that puts them in the
/// buffer.
///
/// Inbound counterpart of the outbound payload stash, and kept outside the
/// machine for the same reason: payload is not a decision. One queue per object
/// rather than one slot, because several writes may be waiting their turn — and
/// the machine's FIFO guarantees they are consumed in the order they arrived.
type Inbox = Arc<Mutex<std::collections::HashMap<ObjectId, std::collections::VecDeque<Vec<u8>>>>>;

/// Drop the write permission from a Nextcloud permission string.
///
/// Empty means "the server said nothing", which [`crate::model::is_writable`]
/// reads as writable — so it cannot stay empty here, and gets the read letter
/// instead. Removing `W` is enough for a file; a directory would also need `C`
/// and `K`, but a directory has no outdated copy to be read-only about.
fn withdraw_write(permissions: &str) -> String {
    if permissions.is_empty() {
        return "R".to_string();
    }
    permissions.replace(['W', 'C', 'K'], "")
}

/// Whether the connection is metered, asked rarely.
///
/// The answer comes from the desktop backend, which asks NetworkManager over
/// D-Bus. That is far too expensive to do per read — and pointless, because it
/// changes when somebody walks out of the building, not between two 128 KiB
/// chunks. So it is cached, briefly: long enough that a file being read costs
/// one lookup, short enough that leaving the office is noticed while the user is
/// still opening things.
pub struct Metered {
    desktop: Arc<Mutex<Arc<dyn crate::desktop::Desktop>>>,
    last: Mutex<Option<(std::time::Instant, Option<bool>)>>,
    /// How long an answer is trusted. A field rather than a constant so a test
    /// can watch it expire without waiting out the real half-minute.
    ttl: std::time::Duration,
}

/// The most rows [`Worker::folder_state`] reads for one folder before it gives
/// up and reports nothing.
///
/// The walk runs on every status request for a directory, and a file manager
/// waits for that answer on its main thread, so its cost must have a ceiling
/// whatever the tree. Each row costs database reads plus a `stat` of its blob
/// and of the pins file, and a cached one its ETag sidecar too: about 7-9 µs a
/// row in a release build (`wusel-ipc/tests/folder_latency.rs`), so the ceiling
/// is under 10 ms a folder. Real trees rarely come near it: an unlisted
/// subfolder is decided without descending, and a mixed one ends at the first
/// contrast.
pub const FOLDER_SCAN_BUDGET: usize = 1024;

/// What [`Worker::read_state`] reports: the object's own state, an unpinned
/// directory's folded state, and whether it is a group folder's root.
type StateRead = (Option<FileState>, Option<FolderState>, bool);

/// How long a metering answer is trusted: long enough that a file being read
/// costs one lookup, short enough that leaving the office is noticed while the
/// user is still opening things.
const METERED_TTL: std::time::Duration = std::time::Duration::from_secs(30);

impl Metered {
    /// Reads through the same shared slot the syncer uses, so installing the
    /// real desktop backend after start-up reaches this too.
    #[must_use]
    pub fn new(desktop: Arc<Mutex<Arc<dyn crate::desktop::Desktop>>>) -> Self {
        Self::with_ttl(desktop, METERED_TTL)
    }

    /// The same, with an explicit lifetime for the cached answer — for tests
    /// that need the cache to expire on demand.
    #[must_use]
    pub fn with_ttl(
        desktop: Arc<Mutex<Arc<dyn crate::desktop::Desktop>>>,
        ttl: std::time::Duration,
    ) -> Self {
        Self {
            desktop,
            last: Mutex::new(None),
            ttl,
        }
    }

    /// `None` means "cannot tell", which callers must not read as "free".
    #[must_use]
    pub fn get(&self) -> Option<bool> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, value)) = *last {
            if at.elapsed() < self.ttl {
                return value;
            }
        }
        let desktop = self
            .desktop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let value = desktop.is_metered();
        *last = Some((std::time::Instant::now(), value));
        value
    }
}

/// Real Nextcloud storage quota (used/available bytes), refreshed in the
/// background and served from cache in between.
///
/// Modelled on [`Metered`], with one difference: the underlying check here is
/// a network round-trip, not a local D-Bus call, so it must never block the
/// caller. `snapshot` always answers immediately with whatever is cached (the
/// zero value before the first fetch has landed) and, if that is stale,
/// spawns a refresh on the runtime for *next* time instead of waiting for this
/// one — `statfs` is asked before every save by some applications, and
/// blocking that on the network is exactly the kind of FUSE-thread stall the
/// `put_chunked` "trust the assembled file" check exists to route around
/// elsewhere.
pub struct QuotaCache {
    dav: crate::webdav::WebDavClient,
    rt: Arc<tokio::runtime::Runtime>,
    state: Mutex<QuotaCacheState>,
    ttl: std::time::Duration,
}

struct QuotaCacheState {
    quota: crate::model::Quota,
    fetched_at: Option<std::time::Instant>,
    /// Set while a background refresh is in flight, so a burst of `statfs`
    /// calls before it lands triggers one fetch, not one per call.
    refreshing: bool,
}

impl QuotaCache {
    #[must_use]
    pub fn new(
        dav: crate::webdav::WebDavClient,
        rt: Arc<tokio::runtime::Runtime>,
        ttl: std::time::Duration,
    ) -> Self {
        Self {
            dav,
            rt,
            state: Mutex::new(QuotaCacheState {
                quota: crate::model::Quota::default(),
                fetched_at: None,
                refreshing: false,
            }),
            ttl,
        }
    }

    /// The best known quota right now. Never blocks: if the cache is stale (or
    /// there is nothing cached yet) and no refresh is already running, one is
    /// spawned on `rt` for next time; either way this returns immediately with
    /// whatever was cached going in.
    #[must_use]
    pub fn snapshot(self: &Arc<Self>) -> crate::model::Quota {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let stale = state
            .fetched_at
            .map(|at| at.elapsed() >= self.ttl)
            .unwrap_or(true);
        if stale && !state.refreshing {
            state.refreshing = true;
            let this = Arc::clone(self);
            self.rt.spawn(async move {
                // Logged at `info`, in pairs (this line, then exactly one
                // outcome line below). Silence used to be indistinguishable
                // between "never asked", "still in flight" and "answered with
                // something unusable" — and `statfs` showing the placeholder
                // looks identical in all three, so a stuck quota was
                // undiagnosable from a log without attaching a debugger.
                tracing::info!("fetching the storage quota");
                let result = this.dav.quota().await;
                let mut state = this.state.lock().unwrap_or_else(|e| e.into_inner());
                state.refreshing = false;
                match result {
                    Ok(quota) => {
                        // `available: None` is a *successful* fetch the server
                        // answered unusably (unlimited, or not yet computed) —
                        // reported distinctly, because it leaves `statfs` on the
                        // placeholder and would otherwise read as a failure.
                        match quota.available {
                            Some(available) => tracing::info!(
                                used = quota.used,
                                available,
                                "storage quota updated"
                            ),
                            None => tracing::info!(
                                used = quota.used,
                                "the server reported no usable free-space figure \
                                 (unlimited, or not yet computed) — statfs keeps \
                                 its placeholder"
                            ),
                        }
                        state.quota = quota;
                        state.fetched_at = Some(std::time::Instant::now());
                    }
                    // `fetched_at` is left as it was: a failed first fetch
                    // (`None`) retries on the very next `snapshot` rather than
                    // sitting on the placeholder for a whole TTL, and a failed
                    // refresh of an existing value retries on the next call
                    // too, since that value is already past its TTL.
                    Err(e) => {
                        tracing::warn!(%e, "quota refresh failed; keeping the last known value");
                    }
                }
            });
        }
        state.quota
    }

    /// Start the first fetch now, without waiting for it and without asking for
    /// a value — for mount start-up, so the answer is usually already in by the
    /// time anything asks (`statfs`, i.e. `df`). Without it the *first* `df`
    /// after a mount always reports the placeholder, because that call is what
    /// triggers the fetch it cannot wait for.
    pub fn prime(self: &Arc<Self>) {
        let _ = self.snapshot();
    }
}

/// A running substrate. Dropping it stops every thread.
pub struct Substrate {
    to_fsm: Sender<Event>,
    inbox: Inbox,
    threads: Vec<JoinHandle<()>>,
    /// Kept only so a diagnostics snapshot can report them.
    pools: PoolSizes,
    /// Kept only so a diagnostics snapshot can ask it what it is hydrating.
    content: Arc<dyn ContentSource>,
    /// Set on the way out, so a worker takes no further job from its queue. A
    /// queue that still holds work is abandoned rather than worked off — nobody
    /// is waiting for it once the mount is gone.
    stopping: Arc<std::sync::atomic::AtomicBool>,
    /// Disconnects when the last thread has dropped its half: shutdown waits on
    /// this instead of joining, so the wait can have a deadline. Nothing is ever
    /// sent on it. Behind a `Mutex` only because a bare `Receiver` is not
    /// `Sync`, and the frontend needs the whole substrate to be.
    done: Mutex<Option<Receiver<()>>>,
    /// Dropped first on teardown, to wake the uploader out of its wait so the
    /// join below does not block for a whole retry interval.
    uploader_shutdown: Option<Sender<()>>,
    /// See [`Context::quota`].
    quota: Option<Arc<QuotaCache>>,
    /// The one request-id allocator for every frontend on this substrate. See
    /// [`SubmitHandle`] for why it is shared rather than per-frontend.
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

impl Substrate {
    /// Start the deciding thread and the pools.
    ///
    /// # Errors
    /// If a worker cannot open its own connection to the state database.
    pub fn start(ctx: &Context, pools: Pools) -> crate::Result<(Self, Receiver<Answered>)> {
        let (to_fsm, from_all) = channel::<Event>();
        let (answers_tx, answers_rx) = channel::<Answered>();

        let (db_read_tx, db_read_rx) = channel::<Dispatched>();
        let (db_write_tx, db_write_rx) = channel::<Dispatched>();
        let (file_tx, file_rx) = channel::<Dispatched>();
        // Not a channel: the net pool serves interactive work ahead of
        // background revalidation. See [`NetQueue`].
        let net = NetQueue::new();

        let inbox: Inbox = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let mut threads = Vec::new();
        // Shutdown bookkeeping: a flag every worker consults before taking its
        // next job, and a channel that disconnects once the last thread is gone.
        // See [`SHUTDOWN_GRACE`].
        let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done_tx, done_rx) = channel::<()>();
        // Several threads on one queue: a receiver behind a mutex *is* a work
        // queue, and the lock is held only long enough to take the next item.
        let db_read_rx = Arc::new(Mutex::new(db_read_rx));
        let file_rx = Arc::new(Mutex::new(file_rx));

        for (name, count, rx) in [
            ("wusel-db-read", pools.db_readers, &db_read_rx),
            ("wusel-file", pools.file, &file_rx),
        ] {
            for n in 0..count.max(1) {
                let worker = Worker::open(ctx, Arc::clone(&inbox))?;
                let rx = Arc::clone(rx);
                let back = to_fsm.clone();
                // The flag is checked *before* taking work, so a queue that
                // still holds jobs is abandoned rather than worked off.
                let stop = Arc::clone(&stopping);
                threads.push(spawn_worker(
                    format!("{name}-{n}"),
                    back,
                    worker,
                    move || {
                        if stop.load(std::sync::atomic::Ordering::SeqCst) {
                            return None;
                        }
                        rx.lock().unwrap_or_else(|e| e.into_inner()).recv().ok()
                    },
                    done_tx.clone(),
                ));
            }
        }

        // The net pool takes from its two-tier queue instead of a channel; the
        // end-of-stream contract is the same, so `spawn_worker` is unchanged.
        for n in 0..pools.net.max(1) {
            let worker = Worker::open(ctx, Arc::clone(&inbox))?;
            let queue = Arc::clone(&net);
            let back = to_fsm.clone();
            let stop = Arc::clone(&stopping);
            threads.push(spawn_worker(
                format!("wusel-net-{n}"),
                back,
                worker,
                move || {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return None;
                    }
                    queue.pop()
                },
                done_tx.clone(),
            ));
        }

        // The writer is alone by design, so it takes its queue directly.
        let worker = Worker::open(ctx, Arc::clone(&inbox))?;
        let back = to_fsm.clone();
        let stop = Arc::clone(&stopping);
        threads.push(spawn_worker(
            "wusel-db-write".into(),
            back,
            worker,
            move || {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return None;
                }
                db_write_rx.recv().ok()
            },
            done_tx.clone(),
        ));

        threads.push(spawn_decider(
            to_fsm.clone(),
            from_all,
            Queues {
                db_read: db_read_tx,
                db_write: db_write_tx,
                net: NetSender(Arc::clone(&net)),
                file: file_tx,
            },
            Arc::clone(&net),
            answers_tx,
            ctx.async_upload,
            ctx.write.as_ref().map(|w| Arc::clone(&w.activity)),
            done_tx.clone(),
        ));

        // The uploader: resume anything owed at start-up, and (asynchronously)
        // retry transient failures until they land. It only nudges the decider
        // (the durable record is the source of truth), so it needs the sender and
        // the database path; the scratch dir lets it spot a pending upload whose
        // buffer is gone and resolve it rather than resume it forever.
        //
        // It runs in *both* modes, but differently. Synchronous write-back has no
        // owed uploads of its own to chase — `flush` waited for each — yet a
        // *previous* run (or an old database) can still leave stuck rows behind,
        // and nothing else would ever revisit them. So sync mode makes one
        // start-up reconciliation pass and stops; a mode that keeps the loop then
        // stays, retrying on a growing interval. `retry_in_background` decides —
        // it defaults to `async_upload` but a synchronous frontend that parks a
        // row retriably (a `423`-locked upload on macOS) turns it on so the lock,
        // once it clears, is picked up without waiting for a restart.
        let run_once = !ctx.retry_in_background;
        let uploader_shutdown = {
            let (uploader_shutdown, up_rx) = channel::<()>();
            let up_to_fsm = to_fsm.clone();
            let up_db = ctx.db_path.clone();
            let up_scratch = ctx.scratch_dir.clone();
            let up_announce = ctx.write.as_ref().map(|w| w.invalidations.clone());
            let up_done = done_tx.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("wusel-uploader".into())
                    .spawn(move || {
                        let _done = up_done;
                        uploader_loop(
                            &up_to_fsm,
                            &up_db,
                            &up_scratch,
                            up_announce.as_ref(),
                            run_once,
                            &up_rx,
                        );
                    })
                    .expect("spawn the uploader thread"),
            );
            Some(uploader_shutdown)
        };

        Ok((
            Self {
                to_fsm,
                inbox,
                threads,
                pools: PoolSizes {
                    db_readers: pools.db_readers.max(1),
                    net: pools.net.max(1),
                    file: pools.file.max(1),
                },
                content: Arc::clone(&ctx.content),
                stopping,
                // The original sender is dropped here on purpose: only the
                // threads hold one, so the channel disconnects exactly when the
                // last of them is gone.
                done: Mutex::new(Some(done_rx)),
                uploader_shutdown,
                quota: ctx.quota.clone(),
                // Ids start at 1: zero is left free so a frontend's "no request
                // yet" sentinel can never be mistaken for a real one.
                next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            },
            answers_rx,
        ))
    }

    /// A cloneable handle onto this substrate's request path, for a frontend
    /// that does not own it — the IPC socket served beside the FUSE mount. See
    /// [`SubmitHandle`].
    #[must_use]
    pub fn submit_handle(&self) -> SubmitHandle {
        SubmitHandle {
            to_fsm: self.to_fsm.clone(),
            inbox: Arc::clone(&self.inbox),
            next_id: Arc::clone(&self.next_id),
        }
    }

    /// The account's real storage quota right now, or `None` if this substrate
    /// has no WebDAV client wired up (tests) — the frontend then falls back to
    /// its own placeholder. Never blocks on the network; see [`QuotaCache`].
    #[must_use]
    pub fn quota(&self) -> Option<crate::model::Quota> {
        self.quota.as_ref().map(QuotaCache::snapshot)
    }

    /// A read-only snapshot of what the substrate is doing. See
    /// [`DiagHandle::snapshot`].
    ///
    /// # Errors
    /// If the substrate has stopped, or the decider does not answer in time.
    pub fn snapshot(&self) -> crate::Result<SubstrateSnapshot> {
        self.diag_handle().snapshot()
    }

    /// A cloneable handle for taking snapshots without holding the whole
    /// substrate. The mount moves the substrate into the FUSE session, so the
    /// diagnostics socket — on another thread — holds one of these instead.
    #[must_use]
    pub fn diag_handle(&self) -> DiagHandle {
        DiagHandle {
            to_fsm: self.to_fsm.clone(),
            pools: self.pools,
            content: Arc::clone(&self.content),
        }
    }

    /// Hand a request that carries bytes — a write — to the deciding thread.
    ///
    /// The bytes are parked before the request is sent, so the step that wants
    /// them cannot possibly run first.
    ///
    /// # Errors
    /// If the substrate has stopped.
    pub fn submit_write(&self, request: Request, data: Vec<u8>) -> crate::Result<()> {
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(request.object)
            .or_default()
            .push_back(data);
        self.submit(request)
    }

    /// Tell the machine that nobody is waiting for this request any more.
    ///
    /// The transfer it was riding on gives up at its next step boundary, and
    /// over a metered or throttled link that is the user's bandwidth — and
    /// possibly their money — not merely a tidy-up.
    ///
    /// # Errors
    /// If the substrate has stopped.
    pub fn abandon(&self, request: RequestId) -> crate::Result<()> {
        self.to_fsm
            .send(Event::Abandon(request))
            .map_err(|_| crate::Error::Other("the decider is gone".into()))
    }

    /// Hand a request to the deciding thread.
    ///
    /// # Errors
    /// If the substrate has stopped.
    pub fn submit(&self, request: Request) -> crate::Result<()> {
        self.to_fsm
            .send(Event::Request(request))
            .map_err(|_| crate::Error::Other("the decider is gone".into()))
    }
}

/// How long shutdown waits for the pools before giving up on them.
///
/// Stopping used to be unbounded: every worker was joined, and a worker only
/// notices that it should stop between jobs. One request against an unreachable
/// server therefore held the whole process for as long as the HTTP read timeout
/// (30 s), and a backlog held it for longer — past systemd's stop timeout, which
/// then killed the daemon with `SIGABRT` and a core dump. A restart cost 45
/// seconds and ended in a crash report.
///
/// So the wait is bounded well inside any service manager's patience. What is
/// left running when it expires is abandoned deliberately: the process is about
/// to exit, an unfinished upload is durable in the pending record and resumes at
/// the next start, and everything else is speculative work nobody waits for.
pub const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

impl Drop for Substrate {
    fn drop(&mut self) {
        // Take no *new* work first, so a queue that is still full does not have
        // to be worked off before anybody can stop.
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Wake the uploader — dropping the sender disconnects its wait — so it
        // does not sit out a whole retry interval.
        self.uploader_shutdown.take();
        // The decider returns on this, which drops the pool queues and lets the
        // workers see end-of-stream.
        let _ = self.to_fsm.send(Event::Stop);

        // Wait for every thread to drop its half of `done`, but never longer
        // than the grace. `Disconnected` is the signal that the last one is
        // gone; a timeout means somebody is still inside a job.
        let waiting = self
            .done
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let stopped = matches!(
            waiting.map(|done| done.recv_timeout(SHUTDOWN_GRACE)),
            None | Some(Err(std::sync::mpsc::RecvTimeoutError::Disconnected))
        );
        if stopped {
            // They have all finished, so these joins return at once and leave
            // nothing running behind us.
            for t in self.threads.drain(..) {
                let _ = t.join();
            }
        } else {
            tracing::warn!(
                grace_secs = SHUTDOWN_GRACE.as_secs(),
                "a worker did not finish in time — stopping without it rather than \
                 holding up the shutdown"
            );
            self.threads.clear(); // detach: joining is what we are avoiding
        }
    }
}

/// The uploader.
///
/// It never uploads anything itself — the durable `pending_uploads` records are
/// the source of truth, and the decider owns the buffers — so all it does is
/// nudge the decider to (re)publish anything still owed: once at start-up, to
/// resume what a crash or a shutdown left behind, and then on a growing interval
/// to retry transient failures until they land.
///
/// With `run_once` it makes exactly that start-up pass and returns — synchronous
/// write-back wants no background retry loop, but a previous run's stuck rows
/// still have to be revisited once. Otherwise it stays and retries: the interval
/// doubles (to a cap) while work remains and resets once nothing is owed, so a
/// server that keeps refusing is not hammered while a passing blip is retried
/// soon.
fn uploader_loop(
    to_fsm: &Sender<Event>,
    db_path: &std::path::Path,
    scratch_dir: &std::path::Path,
    // Where an upload resolved here is announced, so the emblem follows it.
    announce: Option<&Sender<Invalidation>>,
    run_once: bool,
    shutdown: &Receiver<()>,
) {
    use std::sync::mpsc::RecvTimeoutError;

    let base = std::env::var("WUSEL_UPLOAD_RETRY_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(3);
    let cap = base.saturating_mul(20).max(30);
    let mut interval = base;

    loop {
        // A fresh connection per pass, like the syncer's: cheap, and it never
        // holds the database while it waits.
        let owed = match StateDb::open_existing(db_path) {
            Ok(db) => {
                // Heal ghost uploads (the node is gone) before resuming the rest,
                // so a database written before the delete-cascade fix stops
                // retrying them forever as no-ops. New deletes clear their own.
                match db.remove_orphaned_uploads() {
                    Ok(n) if n > 0 => {
                        tracing::info!(count = n, "uploader: cleared orphaned pending uploads")
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!(%e, "uploader: orphan sweep failed"),
                }
                let pending = match db.pending_uploads() {
                    Ok(pending) => pending,
                    Err(e) => {
                        tracing::debug!(%e, "uploader: could not read pending uploads");
                        Vec::new()
                    }
                };
                let mut owed = 0usize;
                for p in pending {
                    // `error` records are parked for the user; `pending` and
                    // `locked` are retried (in-flight is deduped by the decider).
                    // A `locked` record retries so the upload lands by itself once
                    // the online editor releases the file.
                    if !matches!(
                        p.state,
                        crate::state::UploadState::Pending | crate::state::UploadState::Locked
                    ) {
                        continue;
                    }
                    // A resumable upload needs its buffer — the durable bytes the
                    // publish sends. If that file is gone (a database from before
                    // the delete-cascade fix, or a scratch dir cleared under us),
                    // the upload can never complete; resuming it every pass would
                    // leave the row `pending` forever with nothing to send. Resolve
                    // it instead of nudging the decider into a doomed publish.
                    if !scratch_dir.join(p.object.0.to_string()).exists() {
                        resolve_lost_buffer(&db, &p, announce);
                        continue;
                    }
                    owed += 1;
                    if to_fsm
                        .send(Event::ResumeUpload {
                            object: p.object,
                            base_etag: p.base_etag,
                            mtime: p.mtime,
                        })
                        .is_err()
                    {
                        return; // the decider is gone
                    }
                }
                owed
            }
            Err(e) => {
                tracing::debug!(%e, "uploader: could not open the state database");
                0
            }
        };

        // Synchronous mode wanted just this one reconciliation pass, not a
        // standing retry loop.
        if run_once {
            return;
        }

        interval = if owed == 0 {
            base
        } else {
            interval.saturating_mul(2).min(cap)
        };
        match shutdown.recv_timeout(std::time::Duration::from_secs(interval)) {
            Err(RecvTimeoutError::Timeout) => {}
            // Signalled, or the substrate dropped its end: stop.
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Resolve a pending upload whose buffer bytes are gone, so it is not resumed on
/// every pass forever.
///
/// A create (`base_etag` empty) whose node already carries a server etag has
/// demonstrably landed — the row is a stale leftover, so clear it (this is the
/// case that leaves the old two-row phantom). Anything else cannot be confirmed
/// and its local bytes are lost, so park it as `error` rather than hide it: a
/// dropped edit is a real failure the user should see, `wusel status` surfaces
/// it, and a re-save starts a fresh, complete upload. Best-effort — a database
/// error here just leaves the row for the next pass.
fn resolve_lost_buffer(
    db: &StateDb,
    p: &crate::state::PendingUpload,
    announce: Option<&Sender<Invalidation>>,
) {
    let landed = p.base_etag.is_empty()
        && matches!(db.node_by_inode(p.object.0), Ok(Some(n)) if !n.etag.is_empty());
    let done = if landed {
        db.clear_pending_upload(p.object)
            .map(|()| "cleared a stale pending upload (already on the server)")
    } else {
        db.set_upload_state(
            p.object,
            crate::state::UploadState::Error,
            Some("the local copy to upload is gone"),
        )
        .map(|()| "parked a pending upload whose local bytes are gone")
    };
    match done {
        Ok(msg) => {
            tracing::info!(object = p.object.0, "uploader: {msg}");
            // Cleared or parked, the file no longer shows "uploading".
            if let (Some(tx), Ok(Some(node))) = (announce, db.node_by_inode(p.object.0)) {
                announce_entry(tx, &node);
            }
        }
        Err(e) => {
            tracing::debug!(%e, object = p.object.0, "uploader: could not resolve a lost-buffer upload")
        }
    }
}

/// Tell the file manager that `node`'s emblem is stale.
///
/// The Nautilus extension caches each file's state until the daemon names the
/// path again — across windows, for as long as the Nautilus process lives. So
/// every change of the state an emblem shows must be announced, the end of an
/// upload as much as its start, or the old emblem stays for good. Emblem only:
/// the frontend turns `Entry` into an extension re-read, never a kernel
/// notification (see the FUSE drain thread).
fn announce_entry(tx: &Sender<Invalidation>, node: &NodeRow) {
    let _ = tx.send(Invalidation::Entry {
        parent: node.parent,
        name: node.name.clone(),
        path: node.path.clone(),
    });
}

/// Where the decider sends work.
struct Queues {
    db_read: Sender<Dispatched>,
    db_write: Sender<Dispatched>,
    net: NetSender,
    file: Sender<Dispatched>,
}

impl Queues {
    /// Hand a job to the pool its executor names.
    ///
    /// `Err` means that pool is gone, which for the caller means one thing —
    /// stop — so the channel's error payload is dropped here rather than
    /// carried: the net pool is not an mpsc channel and has none to give.
    fn send(&self, object: ObjectId, job: Job, deliver: Deliver) -> std::result::Result<(), ()> {
        let d = Dispatched {
            object,
            job,
            deliver,
        };
        // The net pool is two-tiered; everything else is one queue. See
        // [`NetQueue`] for why only this pool needs the distinction.
        if matches!(d.job.executor(), Executor::Net) {
            return self.net.send(d);
        }
        let to = match d.job.executor() {
            Executor::DbRead => &self.db_read,
            Executor::DbWrite => &self.db_write,
            Executor::FileIo => &self.file,
            Executor::Net => unreachable!("handled above"),
        };
        to.send(d).map_err(|_| ())
    }
}

/// The net pool's work queue: two tiers, served strictly in order.
///
/// Every other pool is a plain mpsc channel, and this one deliberately is not.
/// The net pool is the only place where work **nobody waits for** shares a queue
/// with work a user is blocked on — a background directory revalidation
/// ([`wusel_fsm::Action::Refresh`]) is dispatched as an ordinary `ListRemote`,
/// and lands in the same FIFO as the `FetchRange` serving somebody's `read`.
///
/// A single FIFO makes that ordering arbitrary, and at scale it makes it wrong.
/// A cold start against a large tree marks every directory's listing stale at
/// once, so thousands of revalidations queue up; a read dispatched after them
/// waits for all of them. Measured on a real account: a mount that took over
/// half an hour to show a directory, with 1552 revalidations in flight and every
/// worker busy serving them.
///
/// The fix is not a bigger pool — the server is the bottleneck, not the threads.
/// It is that background work may only run on capacity nobody else wants: a
/// worker takes an interactive job whenever one exists, and reaches for the
/// background tier only when the interactive tier is empty. Refreshes therefore
/// still use the whole pool while the mount is idle, which is when they should,
/// and get out of the way the instant a user asks for anything.
struct NetQueue {
    inner: Mutex<NetQueueInner>,
    /// Signalled when work arrives or the queue closes.
    ready: std::sync::Condvar,
}

#[derive(Default)]
struct NetQueueInner {
    interactive: std::collections::VecDeque<Dispatched>,
    background: std::collections::VecDeque<Dispatched>,
    /// The producer is gone; drain what is left, then stop.
    closed: bool,
}

impl NetQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(NetQueueInner::default()),
            ready: std::sync::Condvar::new(),
        })
    }

    /// Take the next job, waiting for one. `None` once the queue is closed and
    /// empty — the same end-of-stream signal a dropped `Sender` gives the other
    /// pools, so [`spawn_worker`] needs no special case.
    fn pop(&self) -> Option<Dispatched> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // Interactive first, always. This one line is the whole fix.
            if let Some(d) = inner.interactive.pop_front() {
                return Some(d);
            }
            if let Some(d) = inner.background.pop_front() {
                return Some(d);
            }
            if inner.closed {
                return None;
            }
            inner = self.ready.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// How much background work is waiting. Read by the decider to keep the
    /// backlog bounded (see `MAX_REFRESH_BACKLOG`).
    fn background_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .background
            .len()
    }
}

#[cfg(test)]
mod net_queue_tests {
    use super::*;
    use wusel_fsm::ObjectId;

    fn job(object: u64) -> Dispatched {
        Dispatched {
            object: ObjectId(object),
            job: Job::ListRemote {
                object: ObjectId(object),
            },
            deliver: Deliver::Flow,
        }
    }

    fn refresh(object: u64) -> Dispatched {
        Dispatched {
            deliver: Deliver::Detached,
            ..job(object)
        }
    }

    #[test]
    fn interactive_work_is_served_ahead_of_a_refresh_backlog() {
        // The bug this queue exists for: a read dispatched *after* thousands of
        // revalidations must not wait for them.
        let q = NetQueue::new();
        let tx = NetSender(Arc::clone(&q));
        for i in 0..1000 {
            tx.send(refresh(i)).expect("open");
        }
        tx.send(job(9999)).expect("open");

        let first = q.pop().expect("a job");
        assert_eq!(
            first.object,
            ObjectId(9999),
            "the interactive job comes first, despite 1000 refreshes queued ahead of it"
        );
    }

    #[test]
    fn background_work_still_runs_when_nothing_else_wants_the_pool() {
        // The other half of the contract: refreshes are deprioritised, not
        // starved. An idle mount must still revalidate.
        let q = NetQueue::new();
        let tx = NetSender(Arc::clone(&q));
        tx.send(refresh(1)).expect("open");
        assert_eq!(q.pop().expect("a job").object, ObjectId(1));
    }

    #[test]
    fn a_dropped_producer_discards_the_queue_and_ends_the_stream() {
        // How the workers learn to exit. The queue is *discarded* rather than
        // handed out: the producer is gone, so nobody is waiting for any of it,
        // and working a backlog off is what made stopping outlast a service
        // manager's patience (see `SHUTDOWN_GRACE`).
        let q = NetQueue::new();
        let tx = NetSender(Arc::clone(&q));
        tx.send(job(1)).expect("open");
        tx.send(refresh(2)).expect("open");
        drop(tx);
        assert!(q.pop().is_none(), "nothing is worked off on the way out");
    }

    #[test]
    fn the_backlog_the_decider_bounds_is_only_the_background_tier() {
        let q = NetQueue::new();
        let tx = NetSender(Arc::clone(&q));
        tx.send(job(1)).expect("open");
        tx.send(refresh(2)).expect("open");
        assert_eq!(q.background_len(), 1, "interactive work is not a backlog");
    }
}

/// The producer half of [`NetQueue`].
///
/// Dropping it closes the queue and wakes every worker, which is how the net
/// pool inherits the shutdown shape of the mpsc pools: the decider owns the
/// producer, the decider returning drops it, the workers see end-of-stream and
/// exit so `Substrate::drop` can join them.
struct NetSender(Arc<NetQueue>);

impl NetSender {
    fn send(&self, d: Dispatched) -> std::result::Result<(), ()> {
        let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return Err(());
        }
        // A detached job is one nobody is waiting for — precisely the definition
        // of background. Nothing else needs to be decided here, and deciding it
        // from the delivery mode rather than from the job kind keeps the two in
        // step by construction.
        if matches!(d.deliver, Deliver::Detached) {
            inner.background.push_back(d);
        } else {
            inner.interactive.push_back(d);
        }
        drop(inner);
        self.0.ready.notify_one();
        Ok(())
    }
}

impl Drop for NetSender {
    fn drop(&mut self) {
        let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        // Discard what is still queued instead of working it off. The producer
        // is gone, so nobody is waiting for any of it, and draining a backlog is
        // how stopping came to take longer than a service manager will wait
        // (see [`SHUTDOWN_GRACE`]).
        inner.interactive.clear();
        inner.background.clear();
        drop(inner);
        self.0.ready.notify_all();
    }
}

/// Where a finished job's result goes.
enum Deliver {
    /// Back to the machine as the object's running flow (the common case).
    Flow,
    /// Nowhere — a background refresh nobody waits for (see [`Action::Refresh`]).
    Detached,
    /// Straight to this one request, beside the object's flow (see
    /// [`Action::ReadBeside`]).
    Beside(RequestId),
}

/// The deciding thread: requests and completions in, actions out.
///
/// It never blocks on anything but its own channel — the one property the whole
/// design is built to preserve.
/// How many background revalidations may be waiting for the net pool before new
/// ones are dropped rather than queued.
///
/// A refresh is best-effort by definition — nobody waits for it, and the next
/// listing of that directory schedules another. So a backlog is not work owed,
/// it is work already overtaken by events: with thousands queued, the oldest are
/// re-reading directories whose listing has since been read again. Dropping the
/// surplus costs nothing and keeps the queue a queue instead of a pile.
///
/// Generous enough that an ordinary browse never reaches it, small enough that a
/// tree walk cannot turn into a backlog measured in hours.
const MAX_REFRESH_BACKLOG: usize = 64;

// Each argument is a separate handle the thread takes over at spawn; a struct
// holding them would exist only to be destructured again on the first line.
#[allow(clippy::too_many_arguments)]
fn spawn_decider(
    self_tx: Sender<Event>,
    events: Receiver<Event>,
    queues: Queues,
    net: Arc<NetQueue>,
    answers: Sender<Answered>,
    async_upload: bool,
    activity: Option<Arc<crate::activity::Activity>>,
    done: Sender<()>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("wusel-fsm".into())
        .spawn(move || {
            // Dropped when this thread ends; see [`SHUTDOWN_GRACE`].
            let _done = done;
            let mut machine = Machine::new();
            machine.set_async_upload(async_upload);
            // Bytes a step produced, waiting for the flow to end so they can go
            // out with the answer. One flow per object is the machine's own
            // invariant, so the object is a sufficient key.
            let mut payloads: std::collections::HashMap<ObjectId, Payload> =
                std::collections::HashMap::new();
            // Objects with a background refresh in flight, so a second one is
            // not started while the first is still running.
            let mut refreshing: std::collections::HashSet<ObjectId> =
                std::collections::HashSet::new();

            while let Ok(event) = events.recv() {
                // The object a completion belongs to, so its leftover payload can
                // be dropped if the flow ended without answering anyone — a
                // detached flow, such as an asynchronous upload, does exactly
                // that, and its payload would otherwise linger.
                let mut completed: Option<ObjectId> = None;
                let actions = match event {
                    Event::Request(r) => machine.on_request(r),
                    // The caller is gone, but its request is still owed an
                    // answer — the machine returns it, so the parked reply is
                    // completed and the kernel lets go of the page it locked.
                    Event::Abandon(id) => machine.abandon(id),
                    Event::Completed {
                        object,
                        completion,
                        payload,
                    } => {
                        // The last step to produce something is the one whose
                        // result the caller wants: a read's bytes supersede the
                        // row that was fetched to find them.
                        if !matches!(payload, Payload::None) {
                            payloads.insert(object, payload);
                        }
                        completed = Some(object);
                        machine.on_completion(object, completion)
                    }
                    Event::Refreshed { object } => {
                        refreshing.remove(&object);
                        Vec::new()
                    }
                    Event::CompletedBeside {
                        request,
                        completion,
                        payload,
                    } => {
                        // A beside read: answer its one caller directly with the
                        // payload it produced. It never touched occupancy or the
                        // object-keyed payload map, so nothing here does either.
                        let outcome = machine.on_beside(request, completion);
                        let _ = answers.send(Answered {
                            requests: vec![request],
                            outcome,
                            payload,
                        });
                        Vec::new()
                    }
                    Event::ResumeUpload {
                        object,
                        base_etag,
                        mtime,
                    } => {
                        // Skip if something is already running for the object —
                        // the initial upload, or an earlier resume — so a retry
                        // never doubles up.
                        if machine.is_busy(object) {
                            Vec::new()
                        } else {
                            // After a restart the registry is empty; re-open the
                            // buffer from the durable record so the publish finds
                            // it. Within a session the buffer is still open, so
                            // leave it as it is.
                            if !machine.registry().facts(object).buffer_open {
                                machine.registry_mut().open(
                                    object,
                                    Buffer {
                                        dirty: true,
                                        base_etag,
                                        pending_mtime: mtime,
                                        ignored: false,
                                    },
                                );
                            }
                            machine.on_request(Request {
                                id: RequestId(0),
                                object,
                                intent: wusel_fsm::Intent::Publish,
                            })
                        }
                    }
                    Event::Diag(reply) => {
                        // The decider owns the machine, so this is the one place
                        // its state can be read without a lock. A dropped
                        // receiver (the asker gave up) is harmless.
                        let _ = reply.send(DeciderDiag {
                            machine: machine.snapshot(),
                            refreshing: refreshing.len(),
                        });
                        Vec::new()
                    }
                    Event::Stop => return,
                };

                // Before anything is dispatched: a flow counts as busy from
                // before its first server request, so a listing beside the
                // machine can tell it was running (see `crate::activity`).
                if let Some(activity) = &activity {
                    activity.set_busy(machine.changing_objects().map(|o| o.0));
                }

                for action in actions {
                    match action {
                        Action::Dispatch { object, job } => {
                            if queues.send(object, job, Deliver::Flow).is_err() {
                                return; // the pool is gone; so are we
                            }
                        }
                        Action::ReadBeside {
                            object,
                            job,
                            request,
                        } => {
                            // Beside the busy flow, answered on its own: a
                            // metadata read that must not wait on an upload.
                            if queues.send(object, job, Deliver::Beside(request)).is_err() {
                                return;
                            }
                        }
                        Action::Refresh { object } => {
                            // Beside the machine, never in front of a caller.
                            // Two guards, both cheap and both necessary: one
                            // refresh per object at a time, and none at all
                            // while that object has real work running — a
                            // reconcile beside a rename or a delete could
                            // resurrect the rows it just removed.
                            if refreshing.contains(&object) || machine.is_busy(object) {
                                continue;
                            }
                            // Third guard: do not let the backlog grow without
                            // bound. A cold start against a large tree marks
                            // every listing stale at once, and queueing all of
                            // them buys nothing — see `MAX_REFRESH_BACKLOG`.
                            if net.background_len() >= MAX_REFRESH_BACKLOG {
                                tracing::debug!(
                                    object = object.0,
                                    "refresh backlog full — skipping this revalidation"
                                );
                                continue;
                            }
                            refreshing.insert(object);
                            if queues
                                .send(object, Job::ListRemote { object }, Deliver::Detached)
                                .is_err()
                            {
                                return;
                            }
                        }
                        Action::Schedule { object, intent } => {
                            // Nobody waits for it, so it gets a ticket nobody
                            // holds: the answer is dropped, the work is not.
                            let _ = self_tx.send(Event::Request(Request {
                                id: RequestId(0),
                                object,
                                intent,
                            }));
                        }
                        Action::Answer {
                            object,
                            requests,
                            outcome,
                        } => {
                            let _ = answers.send(Answered {
                                requests,
                                outcome,
                                payload: payloads.remove(&object).unwrap_or_default(),
                            });
                        }
                    }
                }

                // A flow that has ended and is no longer busy owes no more
                // answers. If it left a payload behind — a detached background
                // upload never answers anyone — drop it, so the map does not
                // grow one stale entry per asynchronous upload.
                if let Some(object) = completed {
                    if !machine.is_busy(object) {
                        payloads.remove(&object);
                    }
                }
            }
        })
        .expect("spawn the decider thread")
}

/// A job on its way to a pool, and whether its answer is owed to anyone.
///
/// A background refresh runs beside the machine, not through it (see
/// [`wusel_fsm::Action::Refresh`]), so its completion must not be fed back —
/// there is no flow it belongs to, and the machine would reject it.
struct Dispatched {
    object: ObjectId,
    job: Job,
    deliver: Deliver,
}

/// One worker: take a job, run it, report the completion.
fn spawn_worker<F>(
    name: String,
    back: Sender<Event>,
    mut worker: Worker,
    mut next: F,
    done: Sender<()>,
) -> JoinHandle<()>
where
    F: FnMut() -> Option<Dispatched> + Send + 'static,
{
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            // Never sent on: dropping it at the end of this thread is the
            // signal shutdown waits for (see [`SHUTDOWN_GRACE`]).
            let _done = done;
            while let Some(d) = next() {
                let (completion, payload) = match (&d.deliver, &d.job) {
                    (Deliver::Detached, Job::ListRemote { object }) => {
                        worker.refresh_beside(*object)
                    }
                    _ => worker.run(d.object, &d.job),
                };
                let event = match d.deliver {
                    Deliver::Detached => {
                        // The work was the point; the answer is nobody's. Report
                        // a failure, though — a refresh that keeps failing
                        // silently is a directory that quietly stops updating.
                        if let Completion::Failed(f) = completion {
                            tracing::debug!(object = d.object.0, ?f, "background refresh failed");
                        }
                        Event::Refreshed { object: d.object }
                    }
                    Deliver::Beside(request) => Event::CompletedBeside {
                        request,
                        completion,
                        payload,
                    },
                    Deliver::Flow => Event::Completed {
                        object: d.object,
                        completion,
                        payload,
                    },
                };
                if back.send(event).is_err() {
                    return;
                }
            }
        })
        .expect("spawn a worker thread")
}

/// A step that could not be carried out. Storage or transport failed; the
/// script ends the flow and everyone waiting is told.
///
/// And the log is told too, which it was not for a long time. Every arm here
/// used to read `Err(_) => failed()`, so a failure became an errno for the
/// kernel and nothing else — no line, no cause, no job name. Two defects found
/// on a real desktop, an EIO on every save and a listing that stalled for
/// seconds, both left the journal completely silent and had to be reproduced in
/// a test before they could even be seen.
///
/// `debug`, not `warn`: some of these are ordinary. A `lookup` of a name that is
/// not there, a read of a file somebody just deleted — the script has a branch
/// for each, and warning about them would train people to ignore the warnings.
/// What matters is that the cause is written down *somewhere* at all.
fn failed(job: &Job, error: &dyn std::fmt::Display) -> (Completion, Payload) {
    failed_at(job_name(job), error)
}

/// The same, where the job is known by name rather than by value — the helper
/// methods a job delegates to.
fn failed_at(what: &'static str, error: &dyn std::fmt::Display) -> (Completion, Payload) {
    // `to_string` allocates, on a path that is already an error. Cheap where it
    // is paid and free everywhere else.
    tracing::debug!(job = what, error = %error.to_string(), "step failed");
    (Completion::Failed(Failure::Io), Payload::None)
}

/// The job's name for a log line — the variant, without its fields.
///
/// A hand-written match rather than `Debug`: the fields can hold a whole write
/// buffer's worth of parameters, and a log line is for reading.
fn job_name(job: &Job) -> &'static str {
    match job {
        Job::ReadNode { .. } => "read-node",
        Job::ReadChild { .. } => "read-child",
        Job::ReadTarget { .. } => "read-target",
        Job::ReadChildren { .. } => "read-children",
        Job::ReadState { .. } => "read-state",
        Job::RecordVersion { .. } => "record-version",
        Job::RecordMtime { .. } => "record-mtime",
        Job::RecordExec { .. } => "record-exec",
        Job::InsertNode { .. } => "insert-node",
        Job::RemoveRows { .. } => "remove-rows",
        Job::MoveRows { .. } => "move-rows",
        Job::FetchRange { .. } => "fetch-range",
        Job::ListRemote { .. } => "list-remote",
        Job::Upload { .. } => "upload",
        Job::ResolveConflict { .. } => "resolve-conflict",
        Job::CreateRemoteDir { .. } => "create-remote-dir",
        Job::DeleteRemote { .. } => "delete-remote",
        Job::MoveRemote { .. } => "move-remote",
        Job::ReplaceRemote { .. } => "replace-remote",
        Job::HydrateBuffer { .. } => "hydrate-buffer",
        Job::HydrateCache { .. } => "hydrate-cache",
        Job::ReadBuffer { .. } => "read-buffer",
        Job::ReadBlob { .. } => "read-blob",
        Job::BufferSize { .. } => "buffer-size",
        Job::StoreBlob { .. } => "store-blob",
        Job::DiscardBuffer { .. } => "discard-buffer",
        Job::CreateBuffer { .. } => "create-buffer",
        Job::WriteBuffer { .. } => "write-buffer",
        Job::TruncateBuffer { .. } => "truncate-buffer",
        Job::MarkPending { .. } => "mark-pending",
        Job::ClearPending { .. } => "clear-pending",
        Job::SetUploadError { .. } => "set-upload-error",
        Job::SetUploadLocked { .. } => "set-upload-locked",
    }
}

impl From<&wusel_fsm::Precondition> for crate::webdav::Precondition {
    fn from(precondition: &wusel_fsm::Precondition) -> Self {
        match precondition {
            wusel_fsm::Precondition::MustNotExist => Self::MustNotExist,
            wusel_fsm::Precondition::Match(etag) => Self::Match(etag.clone()),
            wusel_fsm::Precondition::Unconditional => Self::Unconditional,
        }
    }
}

/// Upload the file `local` to `remote`, in chunks when it is large.
fn send_file(
    ctx: &WriteContext,
    remote: &str,
    local: &std::path::Path,
    size: u64,
    pre: &crate::webdav::Precondition,
    mtime: Option<i64>,
) -> crate::Result<crate::webdav::PutResult> {
    if size > crate::webdav::CHUNK_SIZE {
        ctx.rt
            .block_on(ctx.dav.put_chunked(remote, local, size, pre, mtime))
    } else {
        let bytes = std::fs::read(local)?;
        ctx.rt
            .block_on(ctx.dav.put_conditional(remote, bytes, pre, mtime))
    }
}

/// [`send_file`] to a name that held the version `pre` asserts. If the file was
/// deleted there meanwhile, saving it here brings it back: there is no version to
/// keep the content apart from, so that is no conflict.
fn send_over(
    ctx: &WriteContext,
    remote: &str,
    local: &std::path::Path,
    size: u64,
    pre: &crate::webdav::Precondition,
    mtime: Option<i64>,
) -> crate::Result<crate::webdav::PutResult> {
    use crate::webdav::{Precondition, PutResult};
    let sent = send_file(ctx, remote, local, size, pre, mtime)?;
    if matches!(sent, PutResult::Conflict)
        && ctx.rt.block_on(ctx.dav.remote_meta(remote))?.is_none()
    {
        return send_file(ctx, remote, local, size, &Precondition::MustNotExist, mtime);
    }
    Ok(sent)
}

/// What a worker can do.
///
/// Every pool gets the same capabilities; which queue a worker takes from is a
/// policy about how its jobs block, not about what it may touch.
struct Worker {
    db: StateDb,
    content: Arc<dyn ContentSource>,
    scratch_dir: PathBuf,
    pins: Arc<crate::pins::Pins>,
    /// What to serve when an outdated pinned file is opened.
    open_pinned: crate::config::OpenPinned,
    /// The connection's cost, asked rarely and shared between workers.
    metered: Arc<Metered>,
    inbox: Inbox,
    write: Option<WriteContext>,
    ignore_patterns: Vec<String>,
    revalidate_secs: u64,
    push_floor_secs: u64,
    invalidate_after: Arc<std::sync::atomic::AtomicI64>,
}

impl Worker {
    fn open(ctx: &Context, inbox: Inbox) -> crate::Result<Self> {
        Ok(Self {
            // Attach, do not initialise: starting a worker must not wait for
            // whoever happens to hold the write lock.
            db: StateDb::open_existing(&ctx.db_path)?,
            content: Arc::clone(&ctx.content),
            scratch_dir: ctx.scratch_dir.clone(),
            pins: Arc::clone(&ctx.pins),
            open_pinned: ctx.open_pinned,
            metered: Arc::clone(&ctx.metered),
            inbox,
            write: ctx.write.clone(),
            ignore_patterns: ctx.ignore_patterns.clone(),
            revalidate_secs: ctx.revalidate_secs,
            push_floor_secs: ctx.push_floor_secs,
            invalidate_after: Arc::clone(&ctx.invalidate_after),
        })
    }

    fn buffer_path(&self, object: ObjectId) -> PathBuf {
        self.scratch_dir.join(object.0.to_string())
    }

    /// Would placing `name` under `parent` land inside a freedesktop trash
    /// directory? Catches a pre-existing `.Trash-<uid>` (synced from the server
    /// or another client) that the mount-root guard in the frontend cannot see.
    /// Uses the parent's path — the same lookup the insert would do anyway.
    fn child_is_trash(&self, parent: ObjectId, name: &str) -> bool {
        match self.db.node_by_inode(parent.0) {
            Ok(Some(node)) => {
                crate::provider::is_trash_path(&crate::provider::child_path(&node.path, name))
            }
            _ => false,
        }
    }

    /// Commit a change locally so `flush` can be answered before the upload
    /// runs: capture the upload target now, make the buffer durable, and record
    /// the object as owed to the server. The record is what a background or
    /// resumed upload works from, and what stops a crash between close and
    /// upload from losing the change.
    fn mark_pending(
        &self,
        object: ObjectId,
        base_etag: &str,
        mtime: Option<i64>,
    ) -> crate::Result<()> {
        // Fetch the row once: its path is the upload target — resolved now and
        // stored, not re-walked later when a rename may have moved the object —
        // and its parent/name identify the entry whose emblem refreshes below.
        let node = self.db.node_by_inode(object.0)?;
        let remote_path = node.as_ref().map(|n| n.path.clone()).unwrap_or_default();
        // The bytes must be on disk before "saved" is true: the pending record
        // points at this buffer, and a crash must not leave it pointing at a
        // half-written file.
        if let Ok(f) = std::fs::File::open(self.buffer_path(object)) {
            let _ = f.sync_all();
        }
        // Reflect the committed length on the row now. The upload is
        // asynchronous, so `getattr` runs against this row long before the
        // bytes reach the server; without this it would keep reporting the
        // pre-write size — zero for a freshly created file — so a file just
        // copied in shows as 0 bytes until (and unless) the upload lands. The
        // size the server will confirm is exactly the buffer's current length.
        if let Ok(meta) = std::fs::metadata(self.buffer_path(object)) {
            let _ = self.db.set_size(object.0, meta.len());
        }
        self.db
            .mark_pending_upload(object, &remote_path, base_etag, mtime)?;
        // Show "uploading" the moment the save commits.
        if let (Some(node), Some(write)) = (node.as_ref(), self.write.as_ref()) {
            announce_entry(&write.invalidations, node);
        }
        Ok(())
    }

    /// [`announce_entry`] for `object`, if this substrate has a frontend to
    /// tell and the row still exists.
    fn announce(&self, object: ObjectId) {
        if let (Some(write), Ok(Some(node))) =
            (self.write.as_ref(), self.db.node_by_inode(object.0))
        {
            announce_entry(&write.invalidations, &node);
        }
    }

    /// Carry out one job for the flow running on `holder`.
    ///
    /// No catch-all arm, deliberately: a job added later must be placed here by
    /// hand, and the compiler names this spot. A silently mishandled step would
    /// surface as a request that never returns.
    fn run(&mut self, holder: ObjectId, job: &Job) -> (Completion, Payload) {
        match job {
            Job::ReadNode { object } => self.read_node(*object),
            Job::ReadChild { parent, name } => match self.db.child_by_name(parent.0, name) {
                Ok(Some(node)) => self.present(node),
                Ok(None) => (Completion::Node(NodeFacts::default()), Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::ReadTarget { parent, name, by } => {
                let found = self.db.child_by_name(parent.0, name).and_then(|node| {
                    let Some(node) = node else { return Ok(None) };
                    let base = self.db.replaceable_version(node.inode, by.0)?;
                    Ok(Some((node, base)))
                });
                match found {
                    Ok(Some((node, base))) => {
                        let node = self.facts_for(&self.served(node));
                        (Completion::Target { node, base }, Payload::None)
                    }
                    Ok(None) => (
                        Completion::Target {
                            node: NodeFacts::default(),
                            base: String::new(),
                        },
                        Payload::None,
                    ),
                    Err(e) => failed(job, &e),
                }
            }
            Job::ReadState { object, buffered } => match self.read_state(*object, *buffered) {
                Ok((state, folder, group_root)) => (
                    Completion::StateKnown,
                    Payload::State {
                        state,
                        folder,
                        group_root,
                    },
                ),
                Err(e) => failed(job, &e),
            },
            Job::TruncateBuffer { object, size } => match self.truncate_buffer(*object, *size) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::RecordMtime { object, mtime } => match self.db.set_mtime(object.0, *mtime) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::RecordExec { object, exec } => match self.db.set_exec(object.0, *exec) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::ReadChildren { object } => match self.db.children_of(object.0) {
                Ok(rows) => (Completion::Listed, Payload::Entries(rows)),
                Err(e) => failed(job, &e),
            },
            Job::RecordVersion {
                object,
                etag,
                size,
                ours,
            } => {
                let recorded = if *ours {
                    self.db.set_etag_size(object.0, etag, *size)
                } else {
                    self.db.set_foreign_etag_size(object.0, etag, *size)
                };
                match recorded {
                    Ok(()) => (Completion::Done, Payload::None),
                    Err(e) => failed(job, &e),
                }
            }
            Job::MarkPending {
                object,
                base_etag,
                mtime,
            } => match self.mark_pending(*object, base_etag, *mtime) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::ClearPending { object } => {
                // A clean landing that resolves a lock the user was told about
                // earns the good-news notice — the counterpart to `UploadLocked`.
                // (A landing through conflict resolution reports itself with
                // `ConflictCopy` instead, so only the direct clear does this.)
                let was_locked = matches!(
                    self.db.pending_upload(*object),
                    Ok(Some(p)) if p.state == crate::state::UploadState::Locked
                );
                match self.db.clear_pending_upload(*object) {
                    Ok(()) => {
                        if was_locked {
                            if let (Some(write), Some(node)) = (
                                self.write.as_ref(),
                                self.db.node_by_inode(object.0).ok().flatten(),
                            ) {
                                write
                                    .desktop
                                    .notify(&crate::desktop::Notice::UploadLockResolved {
                                        path: node.path,
                                    });
                            }
                        }
                        (Completion::Done, Payload::None)
                    }
                    Err(e) => failed(job, &e),
                }
            }
            Job::SetUploadError { object, message } => {
                match self.db.set_upload_state(
                    *object,
                    crate::state::UploadState::Error,
                    Some(message),
                ) {
                    // Parked for good: the emblem must turn to "sync error".
                    Ok(()) => {
                        self.announce(*object);
                        (Completion::Done, Payload::None)
                    }
                    Err(e) => failed(job, &e),
                }
            }
            Job::SetUploadLocked { object, message } => {
                // Tell the user *once*, when the record first turns `locked` —
                // not on every retry while the lock persists, which would be
                // spam. The transition is read from the record's prior state.
                let was_locked = matches!(
                    self.db.pending_upload(*object),
                    Ok(Some(p)) if p.state == crate::state::UploadState::Locked
                );
                match self.db.set_upload_state(
                    *object,
                    crate::state::UploadState::Locked,
                    Some(message),
                ) {
                    Ok(()) => {
                        self.announce(*object);
                        if !was_locked {
                            if let (Some(write), Some(node)) = (
                                self.write.as_ref(),
                                self.db.node_by_inode(object.0).ok().flatten(),
                            ) {
                                write.desktop.notify(&crate::desktop::Notice::UploadLocked {
                                    path: node.path,
                                });
                            }
                        }
                        (Completion::Done, Payload::None)
                    }
                    Err(e) => failed(job, &e),
                }
            }
            Job::InsertNode {
                parent,
                name,
                dir,
                exec,
            } => {
                if *dir {
                    // A directory has to exist on the server before anything can
                    // be put in it, so it is never merely local.
                    failed_at(
                        "insert-node",
                        &"a directory cannot be inserted locally; it is created on the server first",
                    )
                } else if self.child_is_trash(*parent, name) {
                    (Completion::Failed(Failure::NotWritable), Payload::None)
                } else {
                    let inserted = self.db.insert_local_file(parent.0, name).and_then(|row| {
                        if *exec {
                            self.db.set_exec(row.inode, true)
                        } else {
                            Ok(())
                        }
                    });
                    match inserted {
                        Ok(()) => (Completion::Done, Payload::None),
                        Err(e) => failed(job, &e),
                    }
                }
            }
            Job::RemoveRows { object } => {
                // Capture the identity before the rows go, so the removal can be
                // announced *after* it: a frontend re-reads the path on the
                // announcement and must find it gone (→ a delete), never still
                // present. Announcing from `DiscardBuffer` one step earlier would
                // race the removal and could re-assert the vanishing node.
                let gone = self.db.node_by_inode(object.0).ok().flatten();
                match self.remove_rows(*object) {
                    Ok(()) => {
                        if let (Some(write), Some(node)) = (self.write.as_ref(), gone.as_ref()) {
                            announce_entry(&write.invalidations, node);
                        }
                        (Completion::Done, Payload::None)
                    }
                    Err(e) => failed(job, &e),
                }
            }
            Job::MoveRows {
                object,
                to_parent,
                to_name,
            } if self.child_is_trash(*to_parent, to_name) => {
                let _ = object;
                (Completion::Failed(Failure::NotWritable), Payload::None)
            }
            Job::MoveRows {
                object,
                to_parent,
                to_name,
            } => match self.db.move_subtree(object.0, to_parent.0, to_name) {
                Ok(crate::state::Moved { from, to, replaced }) => {
                    // The rows moved; the promise has to follow them. Not
                    // inside the transaction, because the pins are not in this
                    // database any more — so a failure here leaves the rename
                    // standing and says so, loudly. A pin that ends silently is
                    // the outcome worth this much noise.
                    if let Err(e) = self.pins.rename(&from, &to) {
                        tracing::error!(%e, %from, %to,
                            "renamed, but the pin did not follow — re-pin the new path");
                    }
                    let completion = match replaced {
                        Some((old, etag)) => Completion::Replaced {
                            object: ObjectId(old),
                            etag,
                        },
                        None => Completion::Done,
                    };
                    (completion, Payload::None)
                }
                Err(e) => failed(job, &e),
            },
            Job::ReadBuffer {
                object,
                offset,
                len,
            } => match read_range_from_scratch(&self.buffer_path(*object), *offset, *len) {
                Ok(bytes) => (Completion::Bytes, Payload::Bytes(bytes)),
                Err(e) => failed(job, &e),
            },
            Job::CreateBuffer { object } => match self.create_buffer(*object) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::WriteBuffer {
                object,
                offset,
                len,
            } => {
                match self.write_buffer(*object, *offset) {
                    // The caller is owed a count, and a short write would be a
                    // lie: the buffer took all of it or the step failed.
                    Ok(()) => (Completion::Done, Payload::Written(*len)),
                    Err(e) => failed(job, &e),
                }
            }
            Job::DiscardBuffer { object, announce } => {
                // A buffer that is already gone is the outcome we wanted, not an
                // error — every path here is "make sure it is not there".
                let _ = std::fs::remove_file(self.buffer_path(*object));
                // The terminal step of a landed upload: the emblem moves on from
                // "uploading" or "modified". Announced here rather than at
                // `ClearPending`, because a state read before this point still
                // finds the buffer and answers "modified" (see `read_state`). NOT
                // announced in a delete (`announce == false`) — there `RemoveRows`
                // follows and announces once the row is gone, so no re-read can
                // still observe the vanishing node.
                if *announce {
                    self.announce(*object);
                }
                (Completion::Done, Payload::None)
            }
            Job::BufferSize { object } => match std::fs::metadata(self.buffer_path(*object)) {
                Ok(m) => (Completion::Size(m.len()), Payload::None),
                // A missing buffer will not reappear by retrying: past the
                // commit (where this job runs) that would otherwise leave the
                // pending upload `pending` forever, retried on every uploader
                // pass with nothing to send. Park it like any other
                // unrecoverable failure instead.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::debug!(job = "buffer-size", error = %e, "step failed permanently");
                    (Completion::Failed(Failure::Permanent), Payload::None)
                }
                Err(e) => failed(job, &e),
            },
            Job::Upload {
                object,
                size,
                precondition,
                mtime,
            } => self.upload(*object, *size, precondition, *mtime),
            Job::ResolveConflict { object, base_etag } => self.resolve_conflict(*object, base_etag),
            Job::HydrateBuffer { object } => match self.hydrate_buffer(*object) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::StoreBlob { object } => match self.store_blob(*object) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            // The machine has already decided *why* these bytes are wanted —
            // cached or live — and the source carries it out. The two jobs
            // differ in which pool they run on, which is the point: a range GET
            // must not occupy a slot meant for local reads.
            Job::ReadBlob {
                object,
                offset,
                len,
            }
            | Job::FetchRange {
                object,
                offset,
                len,
            } => self.fetch(*object, *offset, *len),
            // Steps that later phases wire. Reported as a failure rather than
            // silently succeeding.
            Job::ListRemote { object } => match self.list_remote(holder, *object) {
                Ok(()) => (Completion::Listed, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::HydrateCache { object } => match self.hydrate_cache(*object) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::CreateRemoteDir { parent, name } if self.child_is_trash(*parent, name) => {
                (Completion::Failed(Failure::NotWritable), Payload::None)
            }
            Job::CreateRemoteDir { parent, name } => match self.create_remote_dir(*parent, name) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::DeleteRemote { object } => match self.delete_remote(*object) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::MoveRemote {
                object,
                to_parent,
                to_name,
            } if self.child_is_trash(*to_parent, to_name) => {
                let _ = object;
                (Completion::Failed(Failure::NotWritable), Payload::None)
            }
            Job::MoveRemote {
                object,
                to_parent,
                to_name,
            } => match self.move_remote(*object, *to_parent, to_name) {
                Ok(()) => (Completion::Done, Payload::None),
                Err(crate::Error::Exists) => (Completion::Failed(Failure::Exists), Payload::None),
                Err(e) => failed(job, &e),
            },
            Job::ReplaceRemote {
                object,
                target,
                precondition,
                edit_of,
            } => match self.replace_remote(*object, *target, precondition, edit_of.as_deref()) {
                Ok(completion) => (completion, Payload::None),
                Err(crate::Error::Denied) => {
                    (Completion::Failed(Failure::NotWritable), Payload::None)
                }
                Err(e) => failed(job, &e),
            },
        }
    }

    /// One read answers everything the next decision turns on — including
    /// whether the cached copy is still current, which means stating a file.
    /// Doing that here, on a worker, is precisely what keeps the three-way
    /// choice in the machine a decision rather than an I/O step.
    fn read_node(&mut self, object: ObjectId) -> (Completion, Payload) {
        match self.db.node_by_inode(object.0) {
            Ok(Some(node)) => self.present(node),
            Ok(None) => (Completion::Node(NodeFacts::default()), Payload::None),
            Err(e) => failed_at("read-node", &e),
        }
    }

    /// Everything the next decision turns on, worked out here so the decision
    /// itself costs nothing.
    /// Whether an outdated local copy may answer this read.
    ///
    /// Ordered by cost, cheapest first, because this runs for every `getattr`
    /// and every open: the configured policy (a comparison), the pin (a cached
    /// file), the blob's freshness (two small reads), and only then the
    /// connection's cost, which is cached with a short life of its own.
    ///
    /// Pinned files only. An unpinned cached file promises nothing — "the next
    /// read goes live" is ordinary VFS behaviour, and serving something outdated
    /// for it would be a bug rather than a policy.
    fn stale_copy_ok(&self, node: &NodeRow) -> bool {
        if self.open_pinned == crate::config::OpenPinned::Newest {
            return false;
        }
        if !self.pins.is_pinned(&node.path).unwrap_or(false) {
            return false;
        }
        if !self.content.is_stale(node) {
            return false; // current, or nothing on disk to serve
        }
        self.open_pinned.decide(self.metered.get()) == crate::config::OpenAction::ServeLocal
    }

    /// Hand a row to the machine and to the frontend, as one answer.
    ///
    /// The single place where "what we will actually serve" is turned into what
    /// everyone else sees — which is why the read-only rule lives here rather
    /// than in two.
    ///
    /// **An outdated offline copy is read-only, whatever made it outdated.** The
    /// permission is withdrawn on the row itself, so the machine refuses a write
    /// with EACCES *and* the frontend reports a mode without the write bits —
    /// which is the part that matters, because it lets an editor open the file
    /// read-only instead of letting somebody type for ten minutes and fail at
    /// save time.
    ///
    /// Editing it would be worse than it looks. The write buffer is seeded from
    /// the *server's* current version and records its ETag as the base, so the
    /// upload would assert it started from the version it never saw and replace
    /// it — silently, with no conflict raised. Refusing the write is not
    /// caution, it is the only honest answer until an edit can be based on the
    /// copy the user actually read.
    fn present(&self, node: NodeRow) -> (Completion, Payload) {
        let node = self.served(node);
        let facts = self.facts_for(&node);
        (Completion::Node(facts), Payload::Node(Box::new(node)))
    }

    /// The row as we serve it: see [`Self::present`].
    fn served(&self, mut node: NodeRow) -> NodeRow {
        if self.stale_copy_ok(&node) {
            node.permissions = withdraw_write(&node.permissions);
        }
        // While a file is being written locally its true length lives in the
        // write buffer; the row's `size` is only committed at flush. Report the
        // buffer's length so `getattr`/`lookup` reflect the growing size at once
        // — the way a native filesystem does. Without it a `stat` mid-write sees
        // the pre-write size (0 for a fresh file), and every atomic save trips on
        // exactly that: an editor writes a `.goutputstream-*`/temp, the file
        // manager stats it while it is still being written (0), then the temp is
        // renamed over the target and the stale 0 is carried onto it until the
        // directory is reloaded.
        if !node.is_dir {
            if let Ok(meta) = std::fs::metadata(self.buffer_path(ObjectId(node.inode))) {
                node.size = meta.len();
            }
        }
        node
    }

    fn facts_for(&self, node: &NodeRow) -> NodeFacts {
        NodeFacts {
            id: ObjectId(node.inode),
            found: true,
            parent: ObjectId(node.parent),
            dir: node.is_dir,
            writable: node.is_writable(),
            etag: node.etag.clone(),
            size: node.size,
            blob_current: self.content.is_cached(node),
            stale_copy_ok: self.stale_copy_ok(node),
            // On the server by id, or by a version our own upload recorded. A
            // local-only row has neither (`insert_local_file` leaves both empty),
            // so a recorded ETag without an id can only mean an upload of ours
            // landed and the listing that would have named it has not — and the
            // next save must treat the file as there, not as a stranger's.
            materialised: node.file_id.is_some() || !node.etag.is_empty(),
            identified: node.file_id.is_some(),
            ignored: crate::ignore::is_ignored(&node.name, &self.ignore_patterns),
            children_loaded: self.db.children_loaded(node.inode).unwrap_or(false),
            listing_stale: self
                .db
                .dir_needs_reload(
                    node.inode,
                    self.revalidate_secs,
                    self.invalidate_after
                        .load(std::sync::atomic::Ordering::SeqCst),
                    self.push_floor_secs,
                )
                .unwrap_or(false),
        }
    }

    /// The object's emblem state, plus — for an unpinned directory — the state
    /// folded from its subtree.
    ///
    /// `buffered` comes from the machine and is not re-derived here: an unsaved
    /// edit is the most actionable thing there is, and it is knowledge only the
    /// machine holds.
    fn read_state(&mut self, object: ObjectId, buffered: bool) -> crate::Result<StateRead> {
        let Some(node) = self.db.node_by_inode(object.0)? else {
            return Err(crate::Error::NotFound);
        };
        let group_root = node.group_root;
        // The machine closes a buffer only once its discard has completed, and
        // a state read runs beside the flow — so it can still be told "open"
        // for a buffer whose file `DiscardBuffer` already removed, right after
        // that step announced the change. The file is the earlier truth.
        let buffered = buffered && self.buffer_path(object).exists();
        match self.state_of_row(&node, buffered)? {
            Some(state) => Ok((Some(state), None, group_root)),
            // An unpinned directory has no content of its own, hence no state.
            // That absence must not swallow the folder's kind — a group folder's
            // root is always a directory, so this is the one path its marker
            // travels — and it is where the folder's own, folded state comes in.
            None => Ok((None, self.folder_state(&node)?, group_root)),
        }
    }

    /// The sync state of a row already in hand; `None` for an unpinned
    /// directory, which has no content state of its own.
    ///
    /// Takes the row rather than an id so [`Self::folder_state`] can ask the same
    /// question of every row it walks without looking each one up again.
    fn state_of_row(&self, node: &NodeRow, buffered: bool) -> crate::Result<Option<FileState>> {
        // A committed change on its way to the server — or parked after a
        // permanent failure — is the state the user most needs to see, so it
        // trumps everything else, including the still-open buffer it rides on.
        if let Some(p) = self.db.pending_upload(ObjectId(node.inode))? {
            return Ok(Some(match p.state {
                crate::state::UploadState::Error => FileState::SyncError,
                crate::state::UploadState::Locked => FileState::Locked,
                crate::state::UploadState::Pending | crate::state::UploadState::Uploading => {
                    FileState::Uploading
                }
            }));
        }
        if buffered {
            // An open buffer with no pending record yet: being edited, not yet
            // flushed.
            return Ok(Some(FileState::Modified));
        }
        if self.pins.is_pinned(&node.path)? {
            // A pin is a promise, and the emblem must report the promise as it
            // actually stands — anything else is read as "this is on your disk"
            // by someone about to lose the network. A directory pin covers files
            // the server grows afterwards, so "pinned but not here" is the
            // everyday case, not an edge one.
            //
            // A directory is exempt: it has no content of its own to be here or
            // missing, and its pin is a promise about the subtree.
            if node.is_dir {
                return Ok(Some(FileState::Pinned));
            }
            return Ok(Some(if self.content.is_cached(node) {
                FileState::Pinned
            } else if self.content.is_stale(node) {
                // Here, but the server has moved on: say so now rather than let
                // the user find out when they are already offline.
                FileState::PinnedStale
            } else {
                FileState::PinnedPending
            }));
        }
        if node.is_dir {
            // A plain directory has no content of its own, so it carries no
            // content state; [`Self::folder_state`] speaks for it instead.
            return Ok(None);
        }
        Ok(Some(if self.content.is_cached(node) {
            FileState::Cached
        } else {
            FileState::OnlineOnly
        }))
    }

    /// An unpinned directory's availability, folded from the rows below it.
    ///
    /// Local only: the state database and the blob cache, never the network —
    /// the status socket promises a file manager an answer it can draw on its
    /// main thread. That makes it a statement about what is *known*:
    ///
    /// * A directory never listed counts as **missing** and is not descended
    ///   into. Its contents are unknown, so opening it costs the network either
    ///   way — the honest answer is "online". (Server rows only ever enter the
    ///   database through a listing, so all an unlisted directory can hold is a
    ///   local create; it does not change that answer.) For the folder asked
    ///   about itself this is an O(1) answer, the common case in a VFS. A
    ///   directory this client created counts as listed and empty only if
    ///   the immediate parent relist confirms it (see [`StateDb::mark_listed_empty`]).
    /// * A file without a server id and no upload queued is local-only — an
    ///   ignored lock file, a create not yet flushed — and is skipped: one
    ///   `.~lock.x#` must not turn a folder "partial".
    /// * Every other file counts by its own [`FileState::is_local`], read by
    ///   the very code that draws the file's emblem ([`Self::state_of_row`],
    ///   without the machine's `buffered`, which only it holds).
    /// * Directories below are walked whether pinned or not: their files say
    ///   for themselves whether a pin was kept.
    ///
    /// The walk stops as soon as it has seen both kinds — that is "partial",
    /// and nothing deeper can change it. It is bounded by
    /// [`FOLDER_SCAN_BUDGET`] rows; a large, uniform subtree that exhausts it
    /// gets `None` (no emblem) rather than a guess.
    ///
    /// The stack is an explicit `Vec` rather than recursion: depth then costs
    /// heap, not call frames, and the budget check sits in one place.
    fn folder_state(&self, dir: &NodeRow) -> crate::Result<Option<FolderState>> {
        if !self.db.children_loaded(dir.inode)? {
            return Ok(Some(FolderState::OnlineOnly));
        }
        let (mut here, mut missing) = (false, false);
        let mut visited = 0usize;
        let mut stack = vec![dir.inode];
        while let Some(inode) = stack.pop() {
            // One row past what the budget has left, and no more: enough to
            // tell "exhausted" from "exactly spent", while a directory of any
            // size costs at most the budget in rows read and held.
            let room = FOLDER_SCAN_BUDGET + 1 - visited;
            for child in self.db.children_of_limited(inode, room)? {
                visited += 1;
                if visited > FOLDER_SCAN_BUDGET {
                    return Ok(None);
                }
                if child.is_dir {
                    if self.db.children_loaded(child.inode)? {
                        stack.push(child.inode);
                    } else {
                        missing = true;
                    }
                } else if child.file_id.is_none()
                    && self.db.pending_upload(ObjectId(child.inode))?.is_none()
                {
                    continue;
                } else if let Some(state) = self.state_of_row(&child, false)? {
                    if state.is_local() {
                        here = true;
                    } else {
                        missing = true;
                    }
                }
                if here && missing {
                    return Ok(Some(FolderState::Partial));
                }
            }
        }
        Ok(Some(FolderState::from_tally(here, missing)))
    }

    /// Drop an object's rows — and, first, the promises they carried.
    ///
    /// The pins and eviction markers go before the rows do, because both are
    /// keyed by path and file id: once the rows are gone there is nothing left
    /// to find them by, and the markers would keep those bytes exempt from the
    /// cache budget for ever.
    fn remove_rows(&mut self, object: ObjectId) -> crate::Result<()> {
        if let Some(node) = self.db.node_by_inode(object.0)? {
            crate::provider::run_unpin_subtree(
                &mut self.db,
                &self.pins,
                self.content.as_ref(),
                &node,
            )?;
        }
        self.db.remove_subtree(object.0)
    }

    /// Resize the write buffer.
    fn truncate_buffer(&self, object: ObjectId, size: u64) -> crate::Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .open(self.buffer_path(object))?
            .set_len(size)?;
        Ok(())
    }

    /// A fresh, empty buffer.
    fn create_buffer(&self, object: ObjectId) -> crate::Result<()> {
        std::fs::create_dir_all(&self.scratch_dir)?;
        std::fs::write(self.buffer_path(object), [])?;
        Ok(())
    }

    /// Put the bytes this write brought into the buffer.
    ///
    /// Taking them from the inbox here — rather than routing them through the
    /// machine — is what lets the decider stay a decider. The queue is popped in
    /// arrival order, which is the same order the machine started the writes in.
    fn write_buffer(&self, object: ObjectId, offset: u64) -> crate::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let data = self
            .inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&object)
            .and_then(std::collections::VecDeque::pop_front)
            .ok_or_else(|| crate::Error::Other("a write arrived without its bytes".into()))?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(self.buffer_path(object))?;
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(&data)?;
        Ok(())
    }

    /// Seed a buffer with the object's current content.
    ///
    /// Streamed, never held whole in memory: editing a file of any size has to
    /// preserve all of it, and a partial copy would silently become the base a
    /// later three-way merge is made of.
    fn hydrate_buffer(&mut self, object: ObjectId) -> crate::Result<()> {
        let Some(node) = self.db.node_by_inode(object.0)? else {
            return Err(crate::Error::NotFound);
        };
        std::fs::create_dir_all(&self.scratch_dir)?;
        let mut out = std::fs::File::create(self.buffer_path(object))?;
        self.content.stream_to(&node, &mut out)
    }

    /// Copy the buffer into the read cache, so the next read stays local.
    ///
    /// The row is read again rather than carried: by now the version step has
    /// recorded the new ETag, so this picks up the version the bytes actually
    /// belong to instead of the one they started from.
    fn store_blob(&mut self, object: ObjectId) -> crate::Result<()> {
        let Some(node) = self.db.node_by_inode(object.0)? else {
            return Err(crate::Error::NotFound);
        };
        let etag = node.etag.clone();
        self.content
            .store_file(&node, &self.buffer_path(object), &etag)
    }

    /// A publish that was already answered "saved" then failed on the network.
    ///
    /// Both server-touching halves of a publish reach here — the direct `PUT`
    /// (`upload`) and the 412 sub-script (`resolve_conflict`) — so the decision
    /// is made once and identically:
    ///
    /// - **permanent** (a `4xx` that is not `408`/`429`, or `507 Insufficient
    ///   Storage` — wrong permissions, a name conflict, no quota): tell the user
    ///   and return [`Failure::Permanent`]. The script's `past_commit` handling
    ///   (see `wusel-fsm`'s `advance`) then routes it to `SetUploadError`, which
    ///   parks the record so it is not retried and keeps the buffer so the edit
    ///   can still be resolved.
    /// - **transient** (a `5xx`, a timeout, a dropped connection): stay silent —
    ///   a notice on every attempt is noise — and return [`Failure::Io`], which
    ///   leaves the record `pending` for the uploader to try again.
    ///
    /// The distinction used to live only in the direct `PUT` step; a permanent
    /// refusal *inside* conflict resolution was flattened to `Failure::Io` by
    /// `failed_at` and retried forever, and the user was never told. Sharing the
    /// decision closes that gap for every frontend.
    fn publish_failed(
        desktop: &dyn crate::desktop::Desktop,
        path: &str,
        e: &crate::Error,
    ) -> (Completion, Payload) {
        // Locked online (423): not a failure and not a dead end — the edit is
        // safe and will upload once the lock clears. Don't flag the tray as an
        // error and don't notify here; the record turns `locked` (where the
        // one-time notice lives) and the uploader retries it.
        if e.is_locked() {
            tracing::debug!(%path, "publish blocked by a server lock; will retry when it clears");
            return (Completion::Failed(Failure::Locked), Payload::None);
        }
        // The edit is only local now — data at risk — so the tray reflects it.
        desktop.set_status(crate::desktop::Status::Error);
        if e.is_permanent() {
            desktop.notify(&crate::desktop::Notice::UploadFailed {
                path: path.to_string(),
                reason: e.to_string(),
            });
            tracing::warn!(%path, error = %e, "publish failed permanently; parked");
            (Completion::Failed(Failure::Permanent), Payload::None)
        } else {
            tracing::debug!(%path, error = %e, "publish failed transiently; will retry");
            (Completion::Failed(Failure::Io), Payload::None)
        }
    }

    /// Send the buffer to the server under the precondition the machine chose.
    ///
    /// A rejection is not an error: `Rejected` is a step outcome the script has
    /// a branch for, and turning it into a failure here would lose the user's
    /// bytes rather than resolve the conflict.
    fn upload(
        &mut self,
        object: ObjectId,
        size: u64,
        precondition: &wusel_fsm::Precondition,
        mtime: Option<i64>,
    ) -> (Completion, Payload) {
        let (Some(write), Ok(Some(node))) = (self.write.as_ref(), self.db.node_by_inode(object.0))
        else {
            return failed_at(
                "upload",
                &"no write context, or the row is gone — nothing to upload against",
            );
        };
        let pre = crate::webdav::Precondition::from(precondition);
        // The desktop indicator belongs around the upload, not around the
        // flow: this is the one step that can stand for minutes, and it is what
        // a user watching the tray is actually waiting on.
        write.desktop.set_status(crate::desktop::Status::Syncing);
        let path = self.buffer_path(object);
        match send_over(write, &node.path, &path, size, &pre, mtime) {
            Ok(crate::webdav::PutResult::Uploaded(etag)) => {
                write.desktop.set_status(crate::desktop::Status::Idle);
                (
                    Completion::Uploaded {
                        etag: etag.unwrap_or_default(),
                        size,
                    },
                    Payload::None,
                )
            }
            // Not an error: the sub-script resolves it, and it sets the
            // indicator back itself once the bytes are safe somewhere.
            Ok(crate::webdav::PutResult::Conflict) => (Completion::Rejected, Payload::None),
            // A permanent refusal is parked and shown; a transient one is
            // retried in silence — the same decision the conflict sub-script makes.
            Err(e) => Self::publish_failed(&*write.desktop, &node.path, &e),
        }
    }

    /// The 412 sub-script: merge if we can, otherwise park the bytes beside the
    /// server's version. One implementation, shared with the engine's own path.
    fn resolve_conflict(&mut self, object: ObjectId, base_etag: &str) -> (Completion, Payload) {
        let Some(write) = self.write.clone() else {
            return failed_at("resolve-conflict", &"no write context");
        };
        let node = match self.db.node_by_inode(object.0) {
            Ok(Some(n)) => n,
            Ok(None) => return failed_at("resolve-conflict", &"the row is gone"),
            Err(e) => return failed_at("resolve-conflict", &e),
        };
        let path = self.buffer_path(object);
        let size = match std::fs::metadata(&path) {
            Ok(m) => m.len(),
            Err(e) => return failed_at("resolve-conflict", &e),
        };
        match run_conflict_resolution(&write, &mut self.db, &node, base_etag, &path, size) {
            // Whichever way it resolved, the bytes ended up safe.
            Ok(()) => {
                write.desktop.set_status(crate::desktop::Status::Idle);
                (Completion::Done, Payload::None)
            }
            // A server write after the local commit failed. Classify it like the
            // direct PUT: a permanent refusal is parked and the user told once, a
            // transient one is retried — never a silent forever-loop.
            Err(e) => Self::publish_failed(&*write.desktop, &node.path, &e),
        }
    }

    /// The shareable half of the engine, or a clear error if this substrate was
    /// started without one (which the substrate-level tests do on purpose).
    fn write_ctx(&self) -> crate::Result<WriteContext> {
        self.write
            .clone()
            .ok_or_else(|| crate::Error::Other("this substrate has no network context".into()))
    }

    /// List a directory on the server and reconcile it into the state, for
    /// the flow running on `holder`.
    fn list_remote(&mut self, holder: ObjectId, object: ObjectId) -> crate::Result<()> {
        let ctx = self.write_ctx()?;
        run_reload_dir(&ctx, &mut self.db, object.0, holder.0)
    }

    /// The background refresh: the same listing, run beside the machine, so it
    /// must stay away from a directory the machine is changing.
    fn refresh_beside(&mut self, object: ObjectId) -> (Completion, Payload) {
        let listed = self
            .write_ctx()
            .and_then(|ctx| run_refresh_beside(&ctx, &mut self.db, object.0));
        match listed {
            Ok(()) => (Completion::Listed, Payload::None),
            Err(e) => failed(&Job::ListRemote { object }, &e),
        }
    }

    /// Fill the read cache with the object's current content.
    ///
    /// Streamed into a temporary file and then handed to the cache, rather than
    /// held in memory: a refresh must work for a file of any size, and the one
    /// thing it may not do is decide how large is too large.
    fn hydrate_cache(&mut self, object: ObjectId) -> crate::Result<()> {
        let Some(node) = self.db.node_by_inode(object.0)? else {
            return Err(crate::Error::NotFound);
        };
        std::fs::create_dir_all(&self.scratch_dir)?;
        let tmp = self.scratch_dir.join(format!("{}.refresh", object.0));
        let outcome = (|| -> crate::Result<()> {
            let mut out = std::fs::File::create(&tmp)?;
            self.content.stream_to(&node, &mut out)?;
            let etag = node.etag.clone();
            self.content.store_file(&node, &tmp, &etag)
        })();
        // The temporary copy is ours alone; it must not survive a failure.
        let _ = std::fs::remove_file(&tmp);
        outcome
    }

    /// Create a directory on the server.
    fn create_remote_dir(&mut self, parent: ObjectId, name: &str) -> crate::Result<()> {
        let ctx = self.write_ctx()?;
        let Some(pnode) = self.db.node_by_inode(parent.0)? else {
            return Err(crate::Error::NotFound);
        };
        let path = child_path(&pnode.path, name);
        if ctx.rt.block_on(ctx.dav.mkcol(&path))? {
            // Ours and empty; the parent's listing that follows brings the row
            // in and records it as listed (see `WriteContext::created_dirs`).
            // One that was already there keeps "never listed": its contents
            // are not ours to know.
            ctx.created_dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(parent.0, name.to_owned());
        }
        ctx.write_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// Delete an object on the server.
    fn delete_remote(&mut self, object: ObjectId) -> crate::Result<()> {
        let ctx = self.write_ctx()?;
        let Some(node) = self.db.node_by_inode(object.0)? else {
            return Err(crate::Error::NotFound);
        };
        ctx.rt.block_on(ctx.dav.delete(&node.path, node.is_dir))?;
        Ok(())
    }

    /// Move an object on the server to a name that has to be free there.
    ///
    /// The exception is `rename(2)`'s own: a directory may take the place of an
    /// empty one. The kernel leaves that check to us, and only the server knows
    /// the answer — our listing may be old, and overwriting would delete whatever
    /// has arrived in the directory since. There is no header that would make the
    /// `MOVE` itself depend on it, so it is asked right before. What it cannot
    /// answer for are the files that never got there, which count just as much.
    fn move_remote(
        &mut self,
        object: ObjectId,
        to_parent: ObjectId,
        to_name: &str,
    ) -> crate::Result<()> {
        let ctx = self.write_ctx()?;
        let (Some(node), Some(parent)) = (
            self.db.node_by_inode(object.0)?,
            self.db.node_by_inode(to_parent.0)?,
        ) else {
            return Err(crate::Error::NotFound);
        };
        let dst = child_path(&parent.path, to_name);
        let there = self.db.child_by_name(to_parent.0, to_name)?;
        let onto_dir = match there {
            Some(there) if node.is_dir && there.is_dir && there.inode != node.inode => {
                if self.holds_unsent(there.inode)? {
                    return Err(crate::Error::Exists);
                }
                true
            }
            _ => false,
        };
        let onto_empty_dir = onto_dir
            && match ctx.rt.block_on(ctx.dav.propfind_dir(&dst)) {
                Ok(children) if children.is_empty() => true,
                Ok(_) => return Err(crate::Error::Exists),
                // Gone in the meantime, so the name is free after all.
                Err(crate::Error::HttpStatus { status: 404, .. }) => false,
                Err(e) => return Err(e),
            };
        ctx.rt.block_on(async {
            if onto_empty_dir {
                ctx.dav.move_replacing(&node.path, &dst, true).await
            } else {
                ctx.dav.move_(&node.path, &dst, node.is_dir).await
            }
        })?;
        ctx.write_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// Whether anything below the directory `inode` exists only here: a file that
    /// was never uploaded, or an edit of one that is.
    fn holds_unsent(&self, inode: u64) -> crate::Result<bool> {
        let mut dirs = vec![inode];
        while let Some(dir) = dirs.pop() {
            for child in self.db.children_of(dir)? {
                if child.is_dir {
                    dirs.push(child.inode);
                } else if (child.file_id.is_none() && child.etag.is_empty())
                    || self.buffer_path(ObjectId(child.inode)).exists()
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Give `target` the content of `object` and remove `object` from the server
    /// (see [`Job::ReplaceRemote`]). Answers with the version `target` is at
    /// afterwards, and whether that is ours.
    ///
    /// The order is the point. Until our bytes are known to be on the server in
    /// their new place, the source is not touched, and any failure leaves
    /// everything as it was and fails the rename. Once they are, nothing may fail
    /// it any more: a source that could not be removed is a leftover file, not a
    /// loss.
    fn replace_remote(
        &mut self,
        object: ObjectId,
        target: ObjectId,
        precondition: &wusel_fsm::Precondition,
        edit_of: Option<&str>,
    ) -> crate::Result<Completion> {
        let ctx = self.write_ctx()?;
        let (Some(source), Some(target)) = (
            self.db.node_by_inode(object.0)?,
            self.db.node_by_inode(target.0)?,
        ) else {
            return Err(crate::Error::NotFound);
        };
        // Refused before anything has happened, as the rows would refuse it after.
        if crate::provider::is_trash_path(&target.path) {
            return Err(crate::Error::Denied);
        }
        // An edit not uploaded yet is the newest there is; otherwise what the
        // server (or the cache) has. A buffer file alone does not make an edit, but
        // one that is on record as owed does, even if nobody has reopened it since
        // the last start.
        let buffer = self.buffer_path(object);
        let staged = self.scratch_dir.join(format!("{}.replace", object.0));
        let reopened = edit_of.is_some();
        let edit_of = match edit_of {
            Some(base) => Some(base.to_string()),
            None if buffer.exists() => self.db.pending_upload(object)?.map(|p| p.base_etag),
            None => None,
        };
        let local = if edit_of.is_some() { &buffer } else { &staged };
        // The version whose content is about to be copied, the only one that may be
        // removed afterwards. For an edit that is the one it was made from, not the
        // row's: a listing may have told the row of a newer one, which the edit
        // knows nothing of. Otherwise it is settled before the content is read, so
        // a newer one can only make the removal refuse.
        let source_etag = match &edit_of {
            Some(base) => {
                Some(base.clone()).filter(|b| !b.is_empty() && b != wusel_fsm::UNKNOWN_VERSION)
            }
            None if source.etag.is_empty() => ctx.rt.block_on(ctx.dav.etag_of(&source.path))?,
            None => Some(source.etag.clone()),
        };
        let outcome = (|| {
            if local == &staged {
                std::fs::create_dir_all(&self.scratch_dir)?;
                let mut out = std::fs::File::create(&staged)?;
                self.content.stream_to(&source, &mut out)?;
            }
            ctx.desktop.set_status(crate::desktop::Status::Syncing);
            let updated = self.update_target(&ctx, &source, &target, precondition, local);
            // Failed or not, nothing is left pending: a rename that fails says so
            // to whoever asked for it, and the source is still where it was.
            ctx.desktop.set_status(crate::desktop::Status::Idle);
            updated
        })();
        let _ = std::fs::remove_file(&staged);
        let version = outcome?;
        if !reopened {
            // Nobody has this buffer open. Without an edit it is a copy of what the
            // file held before; with one, that is safe on the server now.
            let _ = std::fs::remove_file(&buffer);
        }
        if !reopened || matches!(version, Completion::Uploaded { .. }) {
            if let Err(e) = self.db.clear_pending_upload(object) {
                tracing::debug!(%e, path = %source.path, "landed, but still on record as owed");
            }
        }

        // From here on the content is safe.
        ctx.write_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let removed = match &source_etag {
            Some(etag) => ctx.rt.block_on(ctx.dav.delete_version(&source.path, etag)),
            // Without a version to name, "what we copied" cannot be told from
            // "what somebody saved there since".
            None => Ok(false),
        };
        match removed {
            Ok(true) => {}
            Ok(false) => tracing::warn!(path = %source.path,
                "replaced the target of a rename, but its source has changed on the server — left there"),
            Err(e) => tracing::warn!(%e, path = %source.path,
                "replaced the target of a rename, but could not remove its source"),
        }
        // The source's own blob belongs to nothing any more; a pin marker would
        // keep it exempt from the cache budget for good.
        if let Some(file_id) = source.file_id {
            self.content.unpin_file(file_id);
        }
        Ok(version)
    }

    /// The upload half of [`Self::replace_remote`].
    fn update_target(
        &mut self,
        ctx: &WriteContext,
        source: &NodeRow,
        target: &NodeRow,
        precondition: &wusel_fsm::Precondition,
        local: &std::path::Path,
    ) -> crate::Result<Completion> {
        use crate::webdav::{Precondition, PutResult};
        let precondition = Precondition::from(precondition);
        let base_etag = match &precondition {
            Precondition::Match(etag) => etag.as_str(),
            Precondition::MustNotExist | Precondition::Unconditional => "",
        };
        let size = std::fs::metadata(local)?.len();
        // A rename keeps the time of the file it moves.
        let mtime = (source.mtime > 0).then_some(source.mtime);
        let sent = send_over(ctx, &target.path, local, size, &precondition, mtime)?;
        Ok(match sent {
            PutResult::Uploaded(etag) => {
                let etag = etag.unwrap_or_default();
                if !etag.is_empty() {
                    // So the next read of what was just saved stays local.
                    if let Err(e) = self.content.store_file(target, local, &etag) {
                        tracing::debug!(%e, path = %target.path, "could not cache a replaced file");
                    }
                }
                Completion::Uploaded { etag, size }
            }
            PutResult::Conflict => {
                run_conflict_resolution(ctx, &mut self.db, target, base_etag, local, size)?;
                // It merged, or made a copy: ask what the name holds now. If that
                // fails, claim the old version — the next listing corrects it, and
                // until then a save based on it is a conflict, not an overwrite.
                let (size, etag) = match ctx.rt.block_on(ctx.dav.remote_meta(&target.path)) {
                    Ok(Some(there)) => there,
                    _ => (target.size, base_etag.to_string()),
                };
                Completion::Resolved { etag, size }
            }
        })
    }

    /// Serve a range through the content source.
    ///
    /// The row is looked up here rather than carried along from the step that
    /// read it: one extra local `SELECT` against a transfer measured in
    /// milliseconds at best is noise, and it keeps engine data out of the
    /// deciding thread entirely.
    fn fetch(&mut self, object: ObjectId, offset: u64, len: u32) -> (Completion, Payload) {
        let Ok(Some(node)) = self.db.node_by_inode(object.0) else {
            return (Completion::Failed(Failure::Stale), Payload::None);
        };
        // The machine may have decided that an outdated local copy is the right
        // answer — a pinned file on a metered connection, or "give me the
        // offline version and I will refresh when I mean to". Asking for it has
        // to be explicit: `read` re-decides on freshness by itself and would go
        // live, which is exactly what the setting exists to avoid. If there is
        // nothing on disk after all, fall through and read live.
        if self.stale_copy_ok(&node) {
            if let Some(bytes) = self.content.read_outdated(&node, offset, len) {
                return (Completion::Bytes, Payload::Bytes(bytes));
            }
        }
        match self.content.read(&node, offset, len) {
            Ok(bytes) => (Completion::Bytes, Payload::Bytes(bytes)),
            // Gone on the server since we listed it: a stale handle, so the
            // reader stops rather than retrying into the same 404.
            Err(crate::Error::NotFound) => (Completion::Failed(Failure::Stale), Payload::None),
            Err(e) => failed_at("fetch-range", &e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        resolve_lost_buffer, uploader_loop, withdraw_write, Event, Invalidation, Metered, Worker,
    };
    use crate::desktop::{Desktop, Notice, Status};
    use crate::model::is_writable;
    use crate::state::{StateDb, UploadState, ROOT_INODE};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use wusel_fsm::{Completion, Failure, ObjectId};

    /// Synchronous write-back runs no standing uploader, but a previous run's
    /// stuck rows must still be revisited once at start-up. In `run_once` mode the
    /// uploader must therefore make exactly one pass — resuming an owed upload
    /// whose buffer is present — and return on its own, without a shutdown signal.
    #[test]
    fn run_once_resumes_owed_uploads_then_returns() {
        use std::sync::mpsc::channel;

        let base = std::env::temp_dir().join(format!("wusel-uploader-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let db_path = base.join("state.sqlite");
        let scratch = base.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        // A resumable owed upload: a node, a pending row, and its buffer on disk.
        let inode = {
            let mut db = StateDb::open(&db_path).unwrap();
            let node = db.insert_local_file(ROOT_INODE, "Report.odt").unwrap();
            db.mark_pending_upload(ObjectId(node.inode), "Report.odt", "", None)
                .unwrap();
            node.inode
        }; // drop the connection before the loop reopens the file
        std::fs::write(scratch.join(inode.to_string()), b"bytes to upload").unwrap();

        let (to_fsm, from_uploader) = channel::<Event>();
        let (_shutdown_tx, shutdown_rx) = channel::<()>();

        // Must return on its own (no shutdown signalled), having resumed the row.
        uploader_loop(&to_fsm, &db_path, &scratch, None, true, &shutdown_rx);

        let ev = from_uploader
            .try_recv()
            .expect("the owed upload was resumed");
        assert!(
            matches!(ev, Event::ResumeUpload { object, .. } if object == ObjectId(inode)),
            "sync-mode start-up must resume the stuck pending upload"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A pending upload whose buffer is gone but which the node proves already
    /// reached the server (a create with a server etag) is a stale leftover —
    /// exactly the phantom two rows an old database kept. It must be cleared, not
    /// resumed for ever.
    #[test]
    fn a_landed_create_with_a_lost_buffer_is_cleared() {
        let mut db = StateDb::open_in_memory().unwrap();
        let node = db.insert_local_file(ROOT_INODE, "Invoice.pdf").unwrap();
        // A server etag means the content is on the server.
        db.set_etag_size(node.inode, "srv-etag", 10).unwrap();
        // A create: `base_etag` empty ("must not exist yet").
        db.mark_pending_upload(ObjectId(node.inode), "Invoice.pdf", "", None)
            .unwrap();
        let p = db.pending_upload(ObjectId(node.inode)).unwrap().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();

        resolve_lost_buffer(&db, &p, Some(&tx));

        assert!(
            db.pending_upload(ObjectId(node.inode)).unwrap().is_none(),
            "a create already on the server must be cleared, not left pending"
        );
        assert!(
            matches!(rx.try_recv(), Ok(Invalidation::Entry { path, .. }) if path == "Invoice.pdf"),
            "clearing the upload must be announced, or the emblem stays at uploading"
        );
    }

    /// An edit whose buffer is gone cannot be confirmed to have landed — the
    /// local change may be lost — so it is parked as `error` for the user rather
    /// than silently dropped or resumed for ever.
    #[test]
    fn an_edit_with_a_lost_buffer_is_parked_as_error() {
        let mut db = StateDb::open_in_memory().unwrap();
        let node = db.insert_local_file(ROOT_INODE, "Draft.odt").unwrap();
        db.set_etag_size(node.inode, "e1", 20).unwrap();
        // An edit based on a known version: `base_etag` non-empty.
        db.mark_pending_upload(ObjectId(node.inode), "Draft.odt", "e1", None)
            .unwrap();
        let p = db.pending_upload(ObjectId(node.inode)).unwrap().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();

        resolve_lost_buffer(&db, &p, Some(&tx));

        let row = db
            .pending_upload(ObjectId(node.inode))
            .unwrap()
            .expect("the row is parked, not removed");
        assert!(
            matches!(row.state, UploadState::Error),
            "an unconfirmable lost-buffer edit must be parked as error"
        );
        assert!(
            matches!(rx.try_recv(), Ok(Invalidation::Entry { path, .. }) if path == "Draft.odt"),
            "parking the upload must be announced, or the emblem never shows the error"
        );
    }

    /// A never-uploaded create (no server etag) whose buffer is gone is real
    /// local data loss — park it as `error` so the user sees it, rather than
    /// clear it as if it had succeeded.
    #[test]
    fn a_never_uploaded_create_with_a_lost_buffer_is_parked_as_error() {
        let mut db = StateDb::open_in_memory().unwrap();
        let node = db.insert_local_file(ROOT_INODE, "New.txt").unwrap();
        // No `set_etag_size`: the node never reached the server (etag empty).
        db.mark_pending_upload(ObjectId(node.inode), "New.txt", "", None)
            .unwrap();
        let p = db.pending_upload(ObjectId(node.inode)).unwrap().unwrap();

        resolve_lost_buffer(&db, &p, None);

        let row = db
            .pending_upload(ObjectId(node.inode))
            .unwrap()
            .expect("the row is parked, not removed");
        assert!(
            matches!(row.state, UploadState::Error),
            "a create that never reached the server must be parked, not cleared"
        );
    }

    /// Withdrawing the write permission is what makes an outdated offline copy
    /// read-only, so it must actually leave the row non-writable — and the empty
    /// string is the trap: `is_writable` reads it as "the server said nothing",
    /// which means writable, so it cannot stay empty.
    #[test]
    fn withdrawing_write_leaves_the_row_read_only() {
        // A file, whatever letters it started with, comes out non-writable.
        assert!(!is_writable(&withdraw_write("RGDNVW"), false));
        assert!(!is_writable(&withdraw_write("RW"), false));
        // The empty string — "server said nothing" — must not survive as
        // writable; it becomes an explicit read letter.
        assert_eq!(withdraw_write(""), "R");
        assert!(!is_writable(&withdraw_write(""), false));
        // A directory's create/rename letters go too, so read-only means it for
        // a directory as well (even though we only apply this to files today).
        assert!(!is_writable(&withdraw_write("RGDNVCK"), true));
        // What was already read-only is left as it was.
        assert!(!is_writable(&withdraw_write("RGD"), false));
    }

    /// The metering answer is cached: it comes from a D-Bus round-trip on every
    /// call otherwise, and it changes when someone leaves the building, not
    /// between two reads of a file.
    #[test]
    fn metered_is_asked_once_and_then_cached() {
        struct Counting(Arc<AtomicUsize>, Option<bool>);
        impl Desktop for Counting {
            fn notify(&self, _n: &crate::desktop::Notice) {}
            fn set_status(&self, _s: crate::desktop::Status) {}
            fn is_metered(&self) -> Option<bool> {
                self.0.fetch_add(1, Ordering::SeqCst);
                self.1
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let backend: Arc<dyn Desktop> = Arc::new(Counting(Arc::clone(&calls), Some(true)));
        let cell = Arc::new(Mutex::new(backend));

        // A normal lifetime: repeated reads share one answer.
        let cached = Metered::new(Arc::clone(&cell));
        assert_eq!(cached.get(), Some(true));
        assert_eq!(cached.get(), Some(true));
        assert_eq!(cached.get(), Some(true));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "three reads of a file must not be three D-Bus round-trips"
        );

        // A zero lifetime: every read is past the window, so every read asks
        // again. This is the other half of the contract — the answer must not
        // be trusted for ever, or leaving the office would never be noticed.
        calls.store(0, Ordering::SeqCst);
        let expiring = Metered::with_ttl(cell, std::time::Duration::ZERO);
        // The values are asserted elsewhere; here only the *number of lookups*
        // matters, so the answers are deliberately dropped.
        assert_eq!(expiring.get(), Some(true));
        assert_eq!(expiring.get(), Some(true));
        assert_eq!(expiring.get(), Some(true));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "an expired answer must be re-asked, not served stale for ever"
        );
    }

    /// A structural assertion, in the spirit of the others in this workspace:
    /// the compiler cannot express "do not throw the error away", so the source
    /// is checked for the shape that does.
    ///
    /// It is worth a test because the shape is *comfortable*. `Err(_) =>
    /// failed()` compiles, reads fine, and silently costs the next person the
    /// only evidence they would have had. Two defects were found on a real
    /// desktop this way, both with an empty journal.
    #[test]
    fn no_step_throws_its_error_away() {
        let source = include_str!("runtime.rs");
        // Assembled rather than written out: a test that searches for a literal
        // it contains finds itself, every time.
        let needle = format!("Err(_) {} failed", "=>");
        let offenders: Vec<&str> = source
            .lines()
            .map(str::trim)
            // Comments may quote the pattern — the one above `failed` does, to
            // explain what it cost.
            .filter(|line| !line.starts_with("//"))
            .filter(|line| line.contains(&needle))
            .collect();
        assert!(
            offenders.is_empty(),
            "a failing step must say what failed — use `failed(job, &e)` or \
             `failed_at(name, &e)`: {offenders:?}"
        );
    }

    /// Records every notice and the last status, so a decision that must *tell
    /// the user* can be asserted without a D-Bus round-trip.
    #[derive(Default)]
    struct Recording {
        notices: Mutex<Vec<Notice>>,
        last_status: Mutex<Option<Status>>,
    }
    impl Desktop for Recording {
        fn notify(&self, n: &Notice) {
            self.notices.lock().unwrap().push(n.clone());
        }
        fn set_status(&self, s: Status) {
            *self.last_status.lock().unwrap() = Some(s);
        }
        fn is_metered(&self) -> Option<bool> {
            None
        }
    }

    fn http(status: u16) -> crate::Error {
        crate::Error::HttpStatus {
            status,
            message: "x".into(),
        }
    }

    /// A permanent publish refusal is shown to the user exactly once and returns
    /// `Permanent`, which the script routes to parking (not an endless retry).
    #[test]
    fn a_permanent_publish_failure_notifies_and_parks() {
        for e in [http(403), http(507), http(409), crate::Error::Denied] {
            let d = Recording::default();
            let (completion, _) = Worker::publish_failed(&d, "docs/report.txt", &e);
            assert_eq!(
                completion,
                Completion::Failed(Failure::Permanent),
                "{e} must park, not retry"
            );
            let notices = d.notices.lock().unwrap();
            assert_eq!(notices.len(), 1, "{e} must tell the user once");
            assert!(
                matches!(&notices[0], Notice::UploadFailed { path, .. } if path == "docs/report.txt"),
                "the notice names the file: {:?}",
                notices[0]
            );
            assert_eq!(*d.last_status.lock().unwrap(), Some(Status::Error));
        }
    }

    /// A transient publish failure stays silent (a notice per attempt is noise)
    /// and returns `Io`, which leaves the record pending for the uploader.
    #[test]
    fn a_transient_publish_failure_is_silent_and_retried() {
        for e in [
            http(500),
            http(503),
            http(429),
            http(408),
            crate::Error::Http("[connect] reset".into()),
        ] {
            let d = Recording::default();
            let (completion, _) = Worker::publish_failed(&d, "docs/report.txt", &e);
            assert_eq!(
                completion,
                Completion::Failed(Failure::Io),
                "{e} must be retried, not parked"
            );
            assert!(
                d.notices.lock().unwrap().is_empty(),
                "{e} must not notify — retries would spam the user"
            );
        }
    }
}
