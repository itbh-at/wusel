// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! The script of a running operation: a straight sequence of steps with
//! decisions between them, never a graph.
//!
//! [`advance`] is the machine itself, and it is a **pure function**: no I/O, no
//! clock, no randomness. That is what makes the whole design testable without a
//! mount, a server or a database — the tests in `tests/script_walk.rs` drive a
//! complete upload, conflict and all, by handing this function a scripted
//! sequence of completions.
//!
//! Between any two steps nothing waits here. A step is handed out, somebody
//! else blocks on it, and its completion comes back as an argument.

use crate::registry::Facts;
use crate::{
    Completion, Failure, Intent, Job, NodeFacts, ObjectId, Precondition, RequestId, UNKNOWN_VERSION,
};

/// Where a running operation stands.
///
/// One step is outstanding at a time — the `Vec` of waiters is the only
/// multiplicity, and it is how Join works: several callers ride one flow and
/// are answered together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub object: ObjectId,
    pub intent: Intent,
    pub step: Step,
    /// Everyone waiting for this flow to finish.
    pub waiters: Vec<RequestId>,
    /// Somebody asked for this flow to be given up. Checked between steps —
    /// never mid-step, because a step with a side effect has to finish and then
    /// be undone rather than be shot in the back.
    pub abort: bool,
    /// Facts carried from one step to the next (a size measured, a version the
    /// server assigned). Kept here rather than re-read, so a step's decision
    /// depends only on what it was given.
    pub carry: Carry,
}

/// What one step tells the next.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carry {
    pub node: NodeFacts,
    pub size: u64,
    pub etag: String,
    /// A rename took the place of a file on the server by updating its content;
    /// `etag` and `size` say what that file holds now, `landed` whether that is
    /// ours.
    pub replaced: bool,
    pub landed: bool,
    /// The version of the file a rename lands on that may be replaced. The machine
    /// fills it in: that file's buffer, which may know better than the state, is
    /// not among the facts of the flow's own object.
    pub target_base: String,
    /// The base the pending record of this upload names.
    pub committed_base: String,
}

/// Which step of its script a flow is on.
///
/// Flat across all intents rather than one enum per intent: [`advance`] then has
/// a single `match` the compiler can check for completeness, which is the point
/// of the design — a new step cannot be added without deciding what follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    // Fetch — read a range.
    FetchNode,
    FetchBytes,
    FetchPrune,
    // Write — put bytes into the buffer, hydrating a base first if needed.
    WriteNode,
    WritePrepare,
    WriteBytes,
    // Stat — one row.
    StatNode,
    // Lookup — resolve a name inside a directory.
    LookNode,
    LookRemote,
    LookChild,
    // State — what an emblem should show.
    StateRead,
    // SetAttr — resize the buffer, set the mtime, the executable bit.
    AttrNode,
    AttrPrepare,
    AttrTruncate,
    AttrMtime,
    AttrExec,
    AttrFinal,
    // Enumerate — list a directory.
    EnumNode,
    EnumRemote,
    EnumChildren,
    // Materialise — a file is deferred, a directory is not.
    MatInsert,
    MatBuffer,
    MatRemote,
    MatList,
    MatLookup,
    // Publish — the upload, and the longest script.
    PubNode,
    PubCommit,
    PubSize,
    PubRebase,
    PubUpload,
    PubConflict,
    PubRecord,
    PubStore,
    PubReload,
    PubClear,
    PubError,
    PubDiscard,
    // Remove — on the parent: resolve the child, hand the delete over.
    RemNode,
    // Delete — on the child: the delete itself.
    DelNode,
    RemRemote,
    RemBuffer,
    RemRows,
    // Move — on the parent: resolve the child, hand the move over.
    MovNode,
    // Relocate — on the child: the move itself.
    RelNode,
    RelTarget,
    MovReplace,
    MovRemote,
    MovRows,
    MovVersion,
    // A Remove or Move parked on its parent while the hand-over runs.
    Handover,
    // Refresh — the server said this changed.
    RefNode,
    RefHydrate,
    // Relist — a background listing nobody waits for.
    RelistRemote,
}

/// What the machine should do with a flow after a step finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Hand this out and wait for its completion.
    Do(Job),
    /// Answer everyone waiting **now**, with success, then keep the flow running
    /// with this job and nobody waiting. This is what makes an upload
    /// asynchronous: `flush` is answered the moment the change is durable, and
    /// the transfer to the server continues on its own behind it.
    AnswerThen(Job),
    /// The flow finished; answer everyone waiting and release the object.
    Done,
    /// The flow failed; report this and release the object.
    Fail(Failure),
    /// The flow was given up. Nobody is waiting any more, so there is nothing
    /// to answer — the object is simply released.
    Abandoned,
    /// The work continues as `intent` on **another** object. Everyone waiting
    /// here is handed over to that flow and answered by it; this flow stays
    /// parked, keeping its own object busy, until the hand-over ends. See
    /// [`Intent::Relocate`] for the one place this is used and why.
    Handoff { object: ObjectId, intent: Intent },
}

/// Begin a script.
///
/// Some intents are settled without any job at all, and that is not an
/// optimisation but the correct answer: publishing an object with no buffer
/// open has genuinely nothing to do, and saying so here keeps a pointless
/// database round-trip off the hot path of every `release`.
#[must_use]
pub fn start(object: ObjectId, intent: Intent, waiter: RequestId, facts: &Facts) -> (Flow, Next) {
    let (step, next) = match &intent {
        Intent::Fetch { .. } => (Step::FetchNode, Next::Do(Job::ReadNode { object })),
        Intent::Write { .. } => (Step::WriteNode, Next::Do(Job::ReadNode { object })),
        Intent::Stat => (Step::StatNode, Next::Do(Job::ReadNode { object })),
        Intent::Lookup { .. } => (Step::LookNode, Next::Do(Job::ReadNode { object })),
        Intent::State => (
            Step::StateRead,
            Next::Do(Job::ReadState {
                object,
                // An unsaved edit outranks anything the disk could say, and the
                // machine is the only place that knows about one.
                buffered: facts.buffer_open,
            }),
        ),
        Intent::SetAttr { .. } => (Step::AttrNode, Next::Do(Job::ReadNode { object })),
        Intent::Enumerate => (Step::EnumNode, Next::Do(Job::ReadNode { object })),
        Intent::Materialise { name, dir, exec } => {
            if *dir {
                // A directory has to exist on the server before anything can be
                // put into it, so it is created there first.
                (
                    Step::MatRemote,
                    Next::Do(Job::CreateRemoteDir {
                        parent: object,
                        name: name.clone(),
                    }),
                )
            } else {
                // A file is deferred: nothing reaches the server until it is
                // published, so a probe file created and deleted in between
                // costs no round-trip at all.
                (
                    Step::MatInsert,
                    Next::Do(Job::InsertNode {
                        parent: object,
                        name: name.clone(),
                        dir: false,
                        exec: *exec,
                    }),
                )
            }
        }
        Intent::Publish => publish_start(object, facts),
        // Both arrive from the kernel as (parent, name), never as an identity,
        // so both begin by resolving the child they are about to act on.
        Intent::Remove { name } => (
            Step::RemNode,
            Next::Do(Job::ReadChild {
                parent: object,
                name: name.clone(),
            }),
        ),
        Intent::Move { from_name, .. } => (
            Step::MovNode,
            Next::Do(Job::ReadChild {
                parent: object,
                name: from_name.clone(),
            }),
        ),
        // Keyed on the object itself, so they read its own row — afresh, because
        // they may have waited behind an upload that changed what that row says.
        Intent::Relocate { .. } => (Step::RelNode, Next::Do(Job::ReadNode { object })),
        Intent::Delete { .. } => (Step::DelNode, Next::Do(Job::ReadNode { object })),
        Intent::Refresh => (Step::RefNode, Next::Do(Job::ReadNode { object })),
        Intent::Relist => (Step::RelistRemote, Next::Do(Job::ListRemote { object })),
    };
    let flow = Flow {
        object,
        intent,
        step,
        waiters: vec![waiter],
        abort: false,
        carry: Carry::default(),
    };
    (flow, next)
}

/// The executable bit a `SetAttr` actually records. A directory's `x` is
/// "may be entered", which is the server's permissions to decide and not a
/// preference we could keep, so on a directory it is dropped.
fn attr_exec(exec: Option<bool>, dir: bool) -> Option<bool> {
    exec.filter(|_| !dir)
}

/// The last change a `SetAttr` makes, if it asks for one: the executable bit.
/// Otherwise the row is read back, so the caller is answered with what the
/// attributes actually became rather than what was asked for.
///
/// Takes the step rather than the flow: the caller is still borrowing the
/// flow's intent, and disjoint fields are what the borrow checker lets both
/// borrows coexist on.
fn attr_exec_or_final(step: &mut Step, object: ObjectId, exec: Option<bool>, dir: bool) -> Next {
    match attr_exec(exec, dir) {
        Some(exec) => {
            *step = Step::AttrExec;
            Next::Do(Job::RecordExec { object, exec })
        }
        None => {
            *step = Step::AttrFinal;
            Next::Do(Job::ReadNode { object })
        }
    }
}

/// The three ways a publish ends before it begins.
fn publish_start(object: ObjectId, facts: &Facts) -> (Step, Next) {
    if !facts.buffer_open {
        // Already published, or never written. `flush` is idempotent by
        // contract, and every `release` of a read-only handle lands here.
        (Step::PubDiscard, Next::Done)
    } else if !facts.buffer_dirty {
        (
            Step::PubDiscard,
            Next::Do(Job::DiscardBuffer {
                object,
                announce: true,
            }),
        )
    } else {
        (Step::PubNode, Next::Do(Job::ReadNode { object }))
    }
}

/// The machine: a step finished — what happens next?
///
/// Pure. Every input is an argument and every output is a return value, which
/// is why a full upload including a conflict can be walked in a unit test.
#[must_use]
pub fn advance(mut flow: Flow, completion: Completion, facts: &Facts) -> (Flow, Next) {
    // Abort is checked *between* steps, which is the only place it is safe: the
    // step that just finished has already had whatever effect it was going to
    // have, and the next one has not started.
    if flow.abort {
        return (flow, Next::Abandoned);
    }
    // One place where a failed step ends its flow. For a publish this is also
    // what keeps the user's bytes: nothing here discards the buffer, so the
    // next flush retries instead of silently losing the edit.
    if let Completion::Failed(f) = completion {
        // One exception, and it is not error handling but bookkeeping: a read
        // that found the object gone on the server drops the row before
        // reporting. Left in place, a file manager sitting in that directory
        // keeps reading it and hammering the server with 404s.
        if flow.step == Step::FetchBytes && matches!(f, Failure::Stale) {
            let object = flow.object;
            flow.step = Step::FetchPrune;
            return (flow, Next::Do(Job::RemoveRows { object }));
        }
        // An upload that failed *after* the local commit — flush was already
        // answered, and a pending record already exists. Steps before the commit
        // (`PubNode`, `PubCommit`) have no record yet, so an ordinary failure
        // there still fails the flush.
        let past_commit = matches!(flow.intent, Intent::Publish)
            && matches!(
                flow.step,
                Step::PubSize
                    | Step::PubRebase
                    | Step::PubUpload
                    | Step::PubConflict
                    | Step::PubRecord
                    | Step::PubStore
                    | Step::PubReload
                    | Step::PubClear
            );
        if past_commit && matches!(f, Failure::Permanent) {
            // Retrying will not help (wrong permissions, a conflict, no quota):
            // park the record as an error so it is visible and not retried, and
            // keep the buffer so it can still be resolved.
            let object = flow.object;
            flow.step = Step::PubError;
            return (
                flow,
                Next::Do(Job::SetUploadError {
                    object,
                    message: format!("{f:?}"),
                }),
            );
        }
        if past_commit && matches!(f, Failure::Locked) {
            // The file is locked online. Mark the record `locked` — visible, and
            // *still* retried (the uploader picks a `locked` record up again) —
            // and keep the buffer. Same terminal step as an error; only the
            // durable record differs, and it is what drives the retry.
            let object = flow.object;
            flow.step = Step::PubError;
            return (
                flow,
                Next::Do(Job::SetUploadLocked {
                    object,
                    message: format!("{f:?}"),
                }),
            );
        }
        // A transient failure past the commit just ends the flow. The pending
        // record is left as `pending` and the buffer is kept, so the uploader
        // retries it. A failure before the commit fails the flush the same way.
        return (flow, Next::Fail(f));
    }

    let object = flow.object;
    let next = match flow.step {
        // --- Fetch ---------------------------------------------------------
        Step::FetchNode => match completion {
            Completion::Node(n) => {
                let r = fetch_source(&flow.intent, object, &n, facts);
                flow.carry.node = n;
                flow.step = Step::FetchBytes;
                r
            }
            _ => wrong_completion(),
        },
        Step::FetchBytes => Next::Done,
        Step::FetchPrune => Next::Fail(Failure::Stale),

        // --- Write ---------------------------------------------------------
        Step::WriteNode => match completion {
            Completion::Node(n) => {
                // Remember the version this edit starts from: it is the
                // precondition a later upload asserts, and without it every
                // save would go out unconditionally and silently overwrite
                // whatever the server had.
                flow.carry.node = n.clone();
                let n = &n;
                if !n.found {
                    Next::Fail(Failure::NotFound)
                } else if n.dir {
                    Next::Fail(Failure::WrongKind)
                } else if !n.writable {
                    Next::Fail(Failure::NotWritable)
                } else if facts.buffer_open {
                    flow.step = Step::WriteBytes;
                    write_bytes(&flow.intent, object)
                } else if n.size > 0 {
                    // The base has to be here in full before it can be edited:
                    // a later three-way merge is made of it, and a partial copy
                    // would silently become the merge base.
                    flow.step = Step::WritePrepare;
                    Next::Do(Job::HydrateBuffer { object })
                } else {
                    flow.step = Step::WritePrepare;
                    Next::Do(Job::CreateBuffer { object })
                }
            }
            _ => wrong_completion(),
        },
        Step::WritePrepare => {
            flow.step = Step::WriteBytes;
            write_bytes(&flow.intent, object)
        }
        Step::WriteBytes => Next::Done,

        // --- Stat ----------------------------------------------------------
        Step::StatNode => match completion {
            Completion::Node(n) => {
                if n.found {
                    Next::Done
                } else {
                    Next::Fail(Failure::NotFound)
                }
            }
            _ => wrong_completion(),
        },

        // --- Lookup ---------------------------------------------------------
        Step::LookNode => match (completion, &flow.intent) {
            (Completion::Node(n), Intent::Lookup { name }) => {
                if !n.found {
                    Next::Fail(Failure::NotFound)
                } else if !n.dir {
                    Next::Fail(Failure::WrongKind)
                } else if n.children_loaded {
                    let name = name.clone();
                    flow.step = Step::LookChild;
                    Next::Do(Job::ReadChild {
                        parent: object,
                        name,
                    })
                } else {
                    flow.step = Step::LookRemote;
                    Next::Do(Job::ListRemote { object })
                }
            }
            _ => wrong_completion(),
        },
        Step::LookRemote => match &flow.intent {
            Intent::Lookup { name } => {
                let name = name.clone();
                flow.step = Step::LookChild;
                Next::Do(Job::ReadChild {
                    parent: object,
                    name,
                })
            }
            _ => wrong_completion(),
        },
        Step::LookChild => match completion {
            Completion::Node(n) => {
                if n.found {
                    Next::Done
                } else {
                    // A negative answer the kernel is allowed to cache.
                    Next::Fail(Failure::NotFound)
                }
            }
            _ => wrong_completion(),
        },

        // --- State ----------------------------------------------------------
        Step::StateRead => Next::Done,

        // --- SetAttr --------------------------------------------------------
        Step::AttrNode => match (completion, &flow.intent) {
            (Completion::Node(n), Intent::SetAttr { size, mtime, exec }) => {
                // As in the write path: the version this change starts from is
                // the precondition its upload will assert. A truncate that
                // forgets it turns every later save into an unconditional
                // overwrite of whatever the server has.
                flow.carry.node = n.clone();
                let n = &n;
                if !n.found {
                    Next::Fail(Failure::NotFound)
                } else if n.dir && size.is_some() {
                    Next::Fail(Failure::WrongKind)
                } else if size.is_some() && !n.writable {
                    Next::Fail(Failure::NotWritable)
                } else if let Some(size) = *size {
                    if facts.buffer_open {
                        flow.step = Step::AttrTruncate;
                        Next::Do(Job::TruncateBuffer { object, size })
                    } else if size == 0 {
                        // The base is about to be discarded wholesale, so
                        // fetching it first would spend a full download on bytes
                        // we throw away. This is the common overwrite path: `cp`
                        // onto an existing file, and every O_TRUNC editor.
                        flow.step = Step::AttrPrepare;
                        Next::Do(Job::CreateBuffer { object })
                    } else {
                        flow.step = Step::AttrPrepare;
                        Next::Do(Job::HydrateBuffer { object })
                    }
                } else if let Some(mtime) = *mtime {
                    flow.step = Step::AttrMtime;
                    Next::Do(Job::RecordMtime { object, mtime })
                } else if let Some(exec) = attr_exec(*exec, n.dir) {
                    flow.step = Step::AttrExec;
                    Next::Do(Job::RecordExec { object, exec })
                } else {
                    // Everything else — the other mode bits, an owner, a
                    // directory's mode — is accepted as a no-op, so the caller
                    // is answered with the attributes it already has.
                    flow.step = Step::AttrFinal;
                    Next::Done
                }
            }
            _ => wrong_completion(),
        },
        Step::AttrPrepare => match &flow.intent {
            Intent::SetAttr { size, .. } => {
                let size = size.unwrap_or(0);
                flow.step = Step::AttrTruncate;
                Next::Do(Job::TruncateBuffer { object, size })
            }
            _ => wrong_completion(),
        },
        Step::AttrTruncate => match &flow.intent {
            Intent::SetAttr { mtime, exec, .. } => match *mtime {
                Some(mtime) => {
                    flow.step = Step::AttrMtime;
                    Next::Do(Job::RecordMtime { object, mtime })
                }
                None => attr_exec_or_final(&mut flow.step, object, *exec, flow.carry.node.dir),
            },
            _ => wrong_completion(),
        },
        Step::AttrMtime => match &flow.intent {
            Intent::SetAttr { exec, .. } => {
                attr_exec_or_final(&mut flow.step, object, *exec, flow.carry.node.dir)
            }
            _ => wrong_completion(),
        },
        Step::AttrExec => {
            flow.step = Step::AttrFinal;
            Next::Do(Job::ReadNode { object })
        }
        Step::AttrFinal => Next::Done,

        // --- Enumerate -----------------------------------------------------
        Step::EnumNode => match completion {
            Completion::Node(n) => {
                let (found, dir, loaded) = (n.found, n.dir, n.children_loaded);
                flow.carry.node = n;
                if !found {
                    Next::Fail(Failure::NotFound)
                } else if !dir {
                    Next::Fail(Failure::WrongKind)
                } else if loaded {
                    // Serve what we have. A stale listing is refreshed in the
                    // background — the one thing that must never happen is
                    // making this caller wait for the server when we already
                    // have an answer.
                    flow.step = Step::EnumChildren;
                    Next::Do(Job::ReadChildren { object })
                } else {
                    // Listing it *now* is the refresh. Without clearing this,
                    // the flow's end would ask for another one — a second
                    // PROPFIND of a directory that was just read, on every cold
                    // listing. It also made a server-side change invisible for
                    // a while: the redundant refresh reconciled the new state
                    // into the database before the syncer ever compared, so
                    // there was nothing left for it to notice.
                    flow.carry.node.listing_stale = false;
                    flow.step = Step::EnumRemote;
                    Next::Do(Job::ListRemote { object })
                }
            }
            _ => wrong_completion(),
        },
        Step::EnumRemote => {
            flow.step = Step::EnumChildren;
            Next::Do(Job::ReadChildren { object })
        }
        Step::EnumChildren => Next::Done,

        // --- Materialise ---------------------------------------------------
        Step::MatInsert => match &flow.intent {
            Intent::Materialise { name, .. } => {
                // The buffer belongs to the *new* object, which only the
                // lookup below can name — so the row is resolved first.
                let name = name.clone();
                flow.step = Step::MatLookup;
                Next::Do(Job::ReadChild {
                    parent: object,
                    name,
                })
            }
            _ => wrong_completion(),
        },
        Step::MatRemote => {
            flow.step = Step::MatList;
            Next::Do(Job::ListRemote { object })
        }
        Step::MatList => match &flow.intent {
            Intent::Materialise { name, .. } => {
                let name = name.clone();
                flow.step = Step::MatLookup;
                Next::Do(Job::ReadChild {
                    parent: object,
                    name,
                })
            }
            _ => wrong_completion(),
        },
        Step::MatLookup => match (completion, &flow.intent) {
            (Completion::Node(n), Intent::Materialise { dir, .. }) => {
                if !n.found {
                    Next::Fail(Failure::Io)
                } else if *dir {
                    Next::Done
                } else {
                    let id = n.id;
                    flow.carry.node = n;
                    flow.step = Step::MatBuffer;
                    Next::Do(Job::CreateBuffer { object: id })
                }
            }
            _ => wrong_completion(),
        },
        Step::MatBuffer => Next::Done,

        // --- Publish -------------------------------------------------------
        Step::PubNode => match completion {
            Completion::Node(n) => {
                if n.found && n.ignored {
                    // An editor's swap file or an office lock: the buffer *is*
                    // the file's content until the file is removed, so it is
                    // kept rather than sent. Decided here and not at the start
                    // because it follows the *name*, and a rename onto a real
                    // document is precisely how such a file gets published.
                    Next::Done
                } else if n.found {
                    flow.carry.node = n;
                    // Commit locally first — record the upload as owed and make
                    // the buffer durable — so `flush` can be answered before the
                    // bytes reach the server.
                    flow.step = Step::PubCommit;
                    flow.carry.committed_base = facts.base_etag.clone();
                    Next::Do(Job::MarkPending {
                        object,
                        base_etag: facts.base_etag.clone(),
                        mtime: facts.pending_mtime,
                    })
                } else {
                    // Unlinked while the buffer was open — the editor deleted
                    // its own swap file. Drop it; do not resurrect the file.
                    flow.step = Step::PubDiscard;
                    Next::Do(Job::DiscardBuffer {
                        object,
                        announce: false,
                    })
                }
            }
            _ => wrong_completion(),
        },
        Step::PubCommit => {
            // The change is safe: durably in the buffer and recorded as owed to
            // the server. Answer `flush`/`release` now — the app is told "saved"
            // truthfully — and let the upload run on with nobody waiting.
            flow.step = Step::PubSize;
            Next::AnswerThen(Job::BufferSize { object })
        }
        Step::PubSize => match completion {
            Completion::Size(size) => {
                flow.carry.size = size;
                if flow.carry.committed_base == facts.base_etag {
                    flow.step = Step::PubUpload;
                    upload(object, size, facts)
                } else {
                    // The file it replaces has landed since the commit. The
                    // record has to say so too, or an upload resumed after a
                    // restart would collide with our own earlier save.
                    flow.carry.committed_base = facts.base_etag.clone();
                    flow.step = Step::PubRebase;
                    Next::Do(Job::MarkPending {
                        object,
                        base_etag: facts.base_etag.clone(),
                        mtime: facts.pending_mtime,
                    })
                }
            }
            _ => wrong_completion(),
        },
        Step::PubRebase => {
            flow.step = Step::PubUpload;
            upload(object, flow.carry.size, facts)
        }
        Step::PubConflict => {
            // The sub-script recorded the version, stored the bytes and
            // reconciled the parent itself — whichever way it resolved. All
            // that is left is to clear the pending record and let the buffer go.
            flow.step = Step::PubClear;
            Next::Do(Job::ClearPending { object })
        }
        Step::PubUpload => match completion {
            Completion::Uploaded { etag, size } => {
                flow.carry.etag = etag.clone();
                flow.carry.size = size;
                flow.step = Step::PubRecord;
                Next::Do(Job::RecordVersion {
                    object,
                    etag,
                    size,
                    ours: true,
                })
            }
            Completion::Rejected => {
                // 412: somebody changed it since we based our edit on it. The
                // sub-script merges, or parks our bytes under a second name —
                // it never drops them.
                flow.step = Step::PubConflict;
                Next::Do(Job::ResolveConflict {
                    object,
                    base_etag: facts.base_etag.clone(),
                })
            }
            _ => wrong_completion(),
        },
        Step::PubRecord => {
            flow.step = Step::PubStore;
            Next::Do(Job::StoreBlob { object })
        }
        Step::PubStore => {
            if flow.carry.node.identified {
                flow.step = Step::PubClear;
                Next::Do(Job::ClearPending { object })
            } else {
                // Its server id is not known yet — a first upload, or an earlier
                // one whose relist failed. Re-listing the parent is what gives the
                // row that id.
                flow.step = Step::PubReload;
                Next::Do(Job::ListRemote {
                    object: flow.carry.node.parent,
                })
            }
        }
        Step::PubReload => {
            flow.step = Step::PubClear;
            Next::Do(Job::ClearPending { object })
        }
        Step::PubClear => {
            flow.step = Step::PubDiscard;
            Next::Do(Job::DiscardBuffer {
                object,
                announce: true,
            })
        }
        // The failure has been recorded on the pending upload. End the flow —
        // nobody is waiting (flush was answered at the commit) — keeping the
        // buffer, so a retry has the bytes to send.
        Step::PubError => Next::Fail(Failure::Io),
        Step::PubDiscard => Next::Done,

        // --- Remove --------------------------------------------------------
        //
        // Like Move: keyed on the parent, so it cannot see an upload of the file
        // still in flight. Dropping the rows underneath that upload let it land
        // anyway and bring the file back. So this only resolves the child and
        // hands the delete over to it (see `Intent::Delete`), parking the parent.
        Step::RemNode => match completion {
            Completion::Node(n) => {
                if n.found {
                    let child = n.id;
                    flow.carry.node = n;
                    flow.step = Step::Handover;
                    Next::Handoff {
                        object: child,
                        intent: Intent::Delete {
                            from_parent: object,
                        },
                    }
                } else {
                    Next::Fail(Failure::NotFound)
                }
            }
            _ => wrong_completion(),
        },
        // Runs on the child, behind anything it was already doing — so an
        // upload in flight has landed by now, and the row says so.
        Step::DelNode => match completion {
            Completion::Node(n) => {
                let (found, materialised) = (n.found, n.materialised);
                flow.carry.node = n;
                if !found {
                    // Gone already, while this waited its turn.
                    Next::Fail(Failure::NotFound)
                } else if materialised {
                    flow.step = Step::RemRemote;
                    Next::Do(Job::DeleteRemote { object })
                } else {
                    // Never published, so there is nothing on the server to
                    // delete — a created-and-deleted temp file costs no
                    // round-trip at all.
                    flow.step = Step::RemBuffer;
                    Next::Do(Job::DiscardBuffer {
                        object,
                        announce: false,
                    })
                }
            }
            _ => wrong_completion(),
        },
        Step::RemRemote => {
            flow.step = Step::RemBuffer;
            Next::Do(Job::DiscardBuffer {
                object: flow.carry.node.id,
                announce: false,
            })
        }
        Step::RemBuffer => {
            flow.step = Step::RemRows;
            Next::Do(Job::RemoveRows {
                object: flow.carry.node.id,
            })
        }
        Step::RemRows => Next::Done,

        // --- Move ----------------------------------------------------------
        //
        // The kernel names a rename by (parent, name), so this flow runs on the
        // parent and cannot see what the file itself is doing — above all an
        // upload of it still in flight, which reads the file's path when it
        // starts. Deciding and moving here raced that upload: the rows moved
        // underneath it and the bytes landed under the old name. So this flow
        // only resolves the child and hands the move over to it (see
        // `Intent::Relocate`); the parent stays parked meanwhile, as the kernel
        // itself keeps the directory locked for the length of a rename.
        Step::MovNode => match (completion, &flow.intent) {
            (
                Completion::Node(n),
                Intent::Move {
                    to_parent, to_name, ..
                },
            ) => {
                if n.found {
                    let child = n.id;
                    let intent = Intent::Relocate {
                        from_parent: object,
                        to_parent: *to_parent,
                        to_name: to_name.clone(),
                    };
                    flow.carry.node = n;
                    flow.step = Step::Handover;
                    Next::Handoff {
                        object: child,
                        intent,
                    }
                } else {
                    Next::Fail(Failure::NotFound)
                }
            }
            _ => wrong_completion(),
        },
        // Parked with nothing outstanding, so no completion can arrive here; the
        // machine ends this flow when the hand-over does.
        Step::Handover => wrong_completion(),

        // --- Relocate ------------------------------------------------------
        //
        // Runs on the child, in its own queue — so by the time it starts, any
        // upload of this file that was in flight has finished, and the row read
        // here says where the file really is now.
        Step::RelNode => match (completion, &flow.intent) {
            (
                Completion::Node(n),
                Intent::Relocate {
                    to_parent, to_name, ..
                },
            ) => {
                let found = n.found;
                flow.carry.node = n;
                let (parent, name) = (*to_parent, to_name.clone());
                if !found {
                    // Removed while this waited its turn.
                    Next::Fail(Failure::NotFound)
                } else {
                    // What a rename does depends on what it lands on.
                    flow.step = Step::RelTarget;
                    Next::Do(Job::ReadTarget {
                        parent,
                        name,
                        by: object,
                    })
                }
            }
            _ => wrong_completion(),
        },
        Step::RelTarget => match (completion, &flow.intent) {
            (
                Completion::Target { node: target, .. },
                Intent::Relocate {
                    to_parent, to_name, ..
                },
            ) => {
                let (to_parent, to_name) = (*to_parent, to_name.clone());
                let mover = &flow.carry.node;
                let onto_file = target.found && !target.dir && target.id != object;
                if target.found && target.dir && !mover.dir {
                    Next::Fail(Failure::WrongKind)
                } else if onto_file && !target.writable {
                    // Taking a document's name is writing it, whichever way an
                    // editor chooses to save.
                    Next::Fail(Failure::NotWritable)
                } else if !mover.materialised {
                    // Never published, so the rename is ours alone and the later
                    // publish sends it under the new name — asserting the version
                    // it replaces, which the machine hands to its buffer. This is
                    // the office-suite atomic save.
                    flow.step = Step::MovRows;
                    Next::Do(Job::MoveRows {
                        object,
                        to_parent,
                        to_name,
                    })
                } else if onto_file && target.materialised && !mover.dir {
                    // The same save, except that the temporary already reached the
                    // server: update the document from it, then drop it there.
                    flow.step = Step::MovReplace;
                    Next::Do(Job::ReplaceRemote {
                        object,
                        target: target.id,
                        precondition: precondition(&flow.carry.target_base),
                        edit_of: facts.buffer_dirty.then(|| facts.base_etag.clone()),
                    })
                } else {
                    flow.step = Step::MovRemote;
                    Next::Do(Job::MoveRemote {
                        object,
                        to_parent,
                        to_name,
                    })
                }
            }
            _ => wrong_completion(),
        },
        Step::MovReplace => match (&completion, &flow.intent) {
            (
                Completion::Uploaded { etag, size } | Completion::Resolved { etag, size },
                Intent::Relocate {
                    to_parent, to_name, ..
                },
            ) => {
                let (to_parent, to_name) = (*to_parent, to_name.clone());
                flow.carry.replaced = true;
                flow.carry.landed = matches!(completion, Completion::Uploaded { .. });
                flow.carry.etag = etag.clone();
                flow.carry.size = *size;
                flow.step = Step::MovRows;
                Next::Do(Job::MoveRows {
                    object,
                    to_parent,
                    to_name,
                })
            }
            _ => wrong_completion(),
        },
        Step::MovRemote => match &flow.intent {
            Intent::Relocate {
                to_parent, to_name, ..
            } => {
                let (to_parent, to_name) = (*to_parent, to_name.clone());
                flow.step = Step::MovRows;
                Next::Do(Job::MoveRows {
                    object,
                    to_parent,
                    to_name,
                })
            }
            _ => wrong_completion(),
        },
        Step::MovRows => {
            if flow.carry.replaced {
                flow.step = Step::MovVersion;
                Next::Do(Job::RecordVersion {
                    object,
                    etag: flow.carry.etag.clone(),
                    size: flow.carry.size,
                    ours: flow.carry.landed,
                })
            } else {
                Next::Done
            }
        }
        Step::MovVersion => Next::Done,

        // --- Refresh -------------------------------------------------------
        Step::RefNode => match completion {
            Completion::Node(n) => {
                if !n.found || n.blob_current {
                    // Gone, or already current: a refresh that has nothing to
                    // do is a success, not an error.
                    Next::Done
                } else {
                    flow.step = Step::RefHydrate;
                    Next::Do(Job::HydrateCache { object })
                }
            }
            _ => wrong_completion(),
        },
        Step::RefHydrate => Next::Done,
        Step::RelistRemote => Next::Done,
    };
    (flow, next)
}

/// Where a read's bytes come from. A pure three-way decision, which it can only
/// be because the freshness of the cached copy was settled by the worker that
/// read the row — stating a file is I/O, and I/O does not happen here.
fn fetch_source(intent: &Intent, object: ObjectId, n: &NodeFacts, facts: &Facts) -> Next {
    let Intent::Fetch { offset, len } = intent else {
        return wrong_completion();
    };
    let (offset, len) = (*offset, *len);
    if !n.found {
        Next::Fail(Failure::NotFound)
    } else if n.dir {
        Next::Fail(Failure::WrongKind)
    } else if facts.buffer_open {
        // An open buffer wins: edits in progress are visible at once, and a
        // creation that has never been published is readable before it exists
        // anywhere else.
        Next::Do(Job::ReadBuffer {
            object,
            offset,
            len,
        })
    } else if n.blob_current || n.stale_copy_ok {
        // Either the copy is current, or it is outdated and the engine has
        // decided that is what the user wants — a pin on a metered connection,
        // or "serve the offline version and let me refresh when I mean to".
        // Whoever hands out the outdated bytes says so; that is not a decision.
        Next::Do(Job::ReadBlob {
            object,
            offset,
            len,
        })
    } else {
        Next::Do(Job::FetchRange {
            object,
            offset,
            len,
        })
    }
}

fn write_bytes(intent: &Intent, object: ObjectId) -> Next {
    match intent {
        Intent::Write { offset, len } => Next::Do(Job::WriteBuffer {
            object,
            offset: *offset,
            len: *len,
        }),
        Intent::Fetch { .. }
        | Intent::Stat
        | Intent::Enumerate
        | Intent::Materialise { .. }
        | Intent::Publish
        | Intent::Remove { .. }
        | Intent::Move { .. }
        | Intent::Relocate { .. }
        | Intent::Delete { .. }
        | Intent::Refresh
        | Intent::Lookup { .. }
        | Intent::State
        | Intent::Relist
        | Intent::SetAttr { .. } => wrong_completion(),
    }
}

/// Send the buffer, `size` bytes of it, to the server.
fn upload(object: ObjectId, size: u64, facts: &Facts) -> Next {
    Next::Do(Job::Upload {
        object,
        size,
        precondition: precondition(&facts.base_etag),
        mtime: facts.pending_mtime,
    })
}

/// What an upload may assert about the server, given the version its content was
/// made from.
///
/// The row is not asked: a listing may have told it of a version this content
/// knows nothing of, and a file created here whose name somebody else has taken
/// since is a conflict to resolve, not a version to replace.
fn precondition(base_etag: &str) -> Precondition {
    match base_etag {
        "" => Precondition::MustNotExist,
        // Asserting absence here would report an ordinary save as a conflict.
        UNKNOWN_VERSION => Precondition::Unconditional,
        etag => Precondition::Match(etag.to_string()),
    }
}

/// A completion that does not belong to the step it arrived for.
///
/// Not reachable through the machine — the executor answers the job it was
/// given — so this is a programming error rather than a runtime condition, and
/// it fails the flow instead of panicking: a wedged operation is recoverable, a
/// panicking decision thread takes the whole mount with it.
fn wrong_completion() -> Next {
    Next::Fail(Failure::Io)
}
