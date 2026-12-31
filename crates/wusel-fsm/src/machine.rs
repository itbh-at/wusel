// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

//! Occupancy: one clipboard per object.
//!
//! A switchboard, not a worker. It records what is running for an object, which
//! step it is on and who is waiting behind it — and it never makes the calls
//! itself. Both entry points return a list of [`Action`]s for the caller to
//! carry out, which is exactly how a decider stays free of I/O: it says what
//! should happen and somebody else does it.

use std::collections::{HashMap, VecDeque};

use crate::collision::{collision, Collision};
use crate::registry::{Buffer, Registry};
use crate::script::{advance, start, Flow, Next, Step};
use crate::{
    Completion, Failure, Intent, Job, NodeFacts, ObjectId, Precondition, Request, RequestId,
    UNKNOWN_VERSION,
};

/// How a flow ended, for everyone who was waiting on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Failed(Failure),
}

/// What the caller should do. The machine never does these itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Hand this to the executor named by [`Job::executor`], along with the
    /// reply handles of everyone waiting, and report back with
    /// [`Machine::on_completion`].
    Dispatch { object: ObjectId, job: Job },
    /// Start this as well, with nobody waiting for it. The machine asks for
    /// follow-up work rather than doing it: serving a stale listing is only
    /// correct if something refreshes it afterwards.
    Schedule { object: ObjectId, intent: Intent },
    /// Re-read this directory from the server, **beside** the machine rather
    /// than through it.
    ///
    /// A background refresh is the one piece of work with nobody waiting for
    /// it, and routing it through occupancy made everybody else wait for it
    /// instead: an `ls` served locally in 20 ms scheduled a refresh, and the
    /// next `ls` — or every `lookup` a file manager makes in that directory —
    /// queued behind a three-second PROPFIND. Aborting would not have helped;
    /// a flow gives up at its next step boundary, and the refresh *is* one
    /// step, so the request in flight still had to finish.
    ///
    /// So it does not become a flow. Nothing is decided about it, which is the
    /// justification: the machine exists to order work that contends, and a
    /// refresh contends with nothing — it reads the server and reconciles rows
    /// in one transaction, which a reader is free to run beside.
    ///
    /// The executor is expected to drop the answer, to refuse a second refresh
    /// of the same object while one runs, and to skip it entirely while that
    /// object is busy with real work.
    Refresh { object: ObjectId },
    /// Run a read-only metadata job **beside** a busy object, then answer this
    /// one request directly with what it produced.
    ///
    /// A `getattr`/`xattr` reads only committed rows — the row an in-flight
    /// upload will not touch until it lands — so it must never queue behind that
    /// upload (minutes, over a slow link). It carries no occupancy and no
    /// ordering, so it does not become a flow the object is busy with; its
    /// answer is delivered on its own, not through the object-keyed payload the
    /// running flow may also be holding.
    ReadBeside {
        object: ObjectId,
        job: Job,
        request: RequestId,
    },
    /// Answer these requests. Note the plural: Join is why.
    Answer {
        /// Whose flow ended. The machine does not need it, but whoever pairs the
        /// answer with the bytes a step produced does — and that pairing must
        /// not be guessed.
        object: ObjectId,
        requests: Vec<RequestId>,
        outcome: Outcome,
    },
}

/// The parent a hand-over keeps parked, when `intent` is one (see
/// [`Next::Handoff`]); its ending — however it ends — releases that parent.
fn handed_over_from(intent: &Intent) -> Option<ObjectId> {
    match intent {
        Intent::Relocate { from_parent, .. } | Intent::Delete { from_parent } => Some(*from_parent),
        Intent::Fetch { .. }
        | Intent::Write { .. }
        | Intent::Stat
        | Intent::Lookup { .. }
        | Intent::State
        | Intent::SetAttr { .. }
        | Intent::Enumerate
        | Intent::Materialise { .. }
        | Intent::Publish
        | Intent::Remove { .. }
        | Intent::Move { .. }
        | Intent::Refresh
        | Intent::Relist => None,
    }
}

/// The answer an abandoned request is owed: an error the dead caller will never
/// read, but which frees whatever the kernel is holding for it.
fn answer_interrupted(object: ObjectId, request: RequestId) -> Action {
    Action::Answer {
        object,
        requests: vec![request],
        outcome: Outcome::Failed(Failure::Interrupted),
    }
}

/// A read-only, name-free picture of the machine's occupancy, for diagnostics.
///
/// This is the view a support tool reads to tell a wedged mount from a busy
/// one. It carries object ids (inode numbers) and the *kind* of work, never a
/// file name — a stuck `lookup` or `remove` names a file, and a support bundle
/// must not carry the user's private names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSnapshot {
    /// One entry per object with work in flight or queued, ordered by id.
    pub objects: Vec<BusyObject>,
    /// Open write buffers, and how many of them are dirty (unsaved edits).
    pub buffers_open: usize,
    pub buffers_dirty: usize,
}

/// What one object is doing, as diagnostics sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyObject {
    /// The inode. A number, never a name.
    pub object: u64,
    /// The kind of the running flow's intent (`fetch`, `publish`, …).
    pub intent: &'static str,
    /// Which step of its script it is on — the value that pinpoints *where* a
    /// stuck flow is stuck.
    pub step: String,
    /// Whether a job is currently handed out to a worker for this object.
    pub outstanding: bool,
    /// How many callers are waiting on this flow (Join), and how many more are
    /// queued behind it. A flow with waiters that never clears is the shape of
    /// the reads that once never got a reply.
    pub waiters: usize,
    pub queued: usize,
    /// Whether the flow has been asked to give up at its next step boundary.
    pub abort: bool,
}

/// What one object is doing. Not in the map = idle.
struct Busy {
    flow: Flow,
    /// The step currently handed out, kept so its completion can be turned into
    /// the right bookkeeping (a created buffer, a discarded one).
    outstanding: Option<Job>,
    /// The outstanding job is not running: it is held back until the upload or the
    /// rename of this other object has ended, and is then handed out (again). See
    /// [`Machine::upload_to_await`].
    awaiting: Option<ObjectId>,
    /// FIFO. This is where `write` → `flush` ordering lives.
    queue: VecDeque<Request>,
}

/// The switchboard.
pub struct Machine {
    busy: HashMap<ObjectId, Busy>,
    /// Single-step read-only reads running beside a busy object, keyed by the
    /// one request each answers. Outside `busy` on purpose: they hold no
    /// occupancy, so they neither block nor are blocked by the flow the object
    /// is busy with.
    beside: HashMap<RequestId, Flow>,
    registry: Registry,
    /// Whether `flush` is answered as soon as the change is durable (the default,
    /// asynchronous write-back) or held until the upload actually lands (the
    /// synchronous fallback). Only [`Next::AnswerThen`] reads it.
    async_upload: bool,
    /// Parents whose hand-over has ended and which are owed their release (see
    /// [`Next::Handoff`]). Collected rather than released on the spot: the flow
    /// that ends a hand-over is itself mid-`settle`, and releasing the parent
    /// there could start work on the very object being settled. Drained at the
    /// end of each entry point, when every object's bookkeeping is whole again.
    releases: Vec<ObjectId>,
    /// `replaced → by`: files that took over the name of one whose upload was
    /// still running. Two objects, but one document on the server, so their
    /// uploads have to run one after the other, and the later one rests on the
    /// version the earlier one lands as. An entry lives until that earlier upload
    /// ends. (A replaced file has lost its row, so nothing replaces it twice.)
    successors: HashMap<ObjectId, ObjectId>,
    /// Objects whose upload or rename ended during this entry point, for whoever
    /// awaits it. Collected and drained like `releases`, for the same reason.
    uploads_ended: Vec<ObjectId>,
}

impl Default for Machine {
    fn default() -> Self {
        Self::new()
    }
}

impl Machine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            busy: HashMap::new(),
            beside: HashMap::new(),
            registry: Registry::new(),
            async_upload: true,
            releases: Vec::new(),
            successors: HashMap::new(),
            uploads_ended: Vec::new(),
        }
    }

    /// Choose asynchronous (`true`, the default) or synchronous (`false`)
    /// write-back. In synchronous mode `flush` waits for the upload and reports
    /// its real result, as it did before the change.
    pub fn set_async_upload(&mut self, async_upload: bool) {
        self.async_upload = async_upload;
    }

    /// The buffer bookkeeping, for the frontend to seed and inspect.
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn registry_mut(&mut self) -> &mut Registry {
        &mut self.registry
    }

    /// Is anything running for this object?
    #[must_use]
    pub fn is_busy(&self, object: ObjectId) -> bool {
        self.busy.contains_key(&object)
    }

    /// Every object whose running or parked flow changes state (see
    /// [`Intent::changes_state`]) — what a listing beside the machine has to
    /// stay away from. Readers are left out: a directory being browsed must not
    /// keep its listing from ever being applied.
    pub fn changing_objects(&self) -> impl Iterator<Item = ObjectId> + '_ {
        self.busy
            .iter()
            .filter(|(_, busy)| busy.flow.intent.changes_state())
            .map(|(object, _)| *object)
    }

    /// A read-only snapshot of what every object is doing.
    ///
    /// The one view that turns "the mount is wedged and the daemon looks idle"
    /// into "object 1234 has a `fetch` stuck at `FetchBytes` with three waiters"
    /// — without a debugger, and without naming a single file. See
    /// [`MachineSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> MachineSnapshot {
        let mut objects: Vec<BusyObject> = self
            .busy
            .iter()
            .map(|(object, busy)| BusyObject {
                object: object.0,
                intent: busy.flow.intent.kind(),
                // `Step` is all unit variants, so `Debug` is the bare variant
                // name — a stable, name-free label.
                step: format!("{:?}", busy.flow.step),
                outstanding: busy.outstanding.is_some() && busy.awaiting.is_none(),
                waiters: busy.flow.waiters.len(),
                queued: busy.queue.len(),
                abort: busy.flow.abort,
            })
            .collect();
        // A stable order, so two snapshots of one state read the same.
        objects.sort_by_key(|o| o.object);
        MachineSnapshot {
            objects,
            buffers_open: self.registry.len(),
            buffers_dirty: self.registry.dirty_count(),
        }
    }

    /// A request arrived from a dispatch thread.
    pub fn on_request(&mut self, request: Request) -> Vec<Action> {
        let mut actions = self.request(request);
        self.release_ended(&mut actions);
        actions
    }

    fn request(&mut self, request: Request) -> Vec<Action> {
        let object = request.object;

        if !self.busy.contains_key(&object) {
            return self.begin(request);
        }

        // The object is busy. A read-only metadata read still must not wait: it
        // reads only committed rows, which the in-flight flow has not changed
        // yet, so run it beside that flow rather than behind it. Without this, a
        // `getattr` on a file being uploaded queues for the whole upload — an
        // `ls` that hangs for minutes over a slow link.
        if matches!(request.intent, Intent::Stat | Intent::State) {
            return self.begin_beside(request);
        }

        let facts = self.registry.facts(object);
        let busy = self.busy.get_mut(&object).expect("checked busy above");
        match collision(&busy.flow, &request.intent, &facts) {
            Collision::Queue => {
                busy.queue.push_back(request);
                Vec::new()
            }
            // A flow that has been given up takes no new riders. Joining one is
            // how a live reader ends up owed an answer that is never sent: the
            // flow reaches its next step boundary, sees `abort`, and ends as
            // [`Next::Abandoned`] — which answers nobody, because "nobody is
            // waiting" is exactly what setting `abort` meant. The joiner *is*
            // waiting. Queue it instead, so it runs as its own flow once this
            // one is gone.
            Collision::Join if busy.flow.abort => {
                busy.queue.push_back(request);
                Vec::new()
            }
            Collision::Join => {
                // One transfer, several answers — the whole point of the row.
                busy.flow.waiters.push(request.id);
                Vec::new()
            }
            Collision::Abort => {
                // A request, not an act: the running flow is marked and gives up
                // at its next step boundary, so a side effect already in flight
                // still finishes and is undone rather than cut off.
                busy.flow.abort = true;
                busy.queue.push_back(request);
                Vec::new()
            }
            Collision::Skip => vec![Action::Answer {
                object,
                requests: vec![request.id],
                outcome: Outcome::Ok,
            }],
        }
    }

    /// Nobody is waiting for this request any more — so it must still be
    /// **answered**, with an error, before the work it was riding on is given up.
    ///
    /// The answer is not optional even though the caller is gone. The kernel
    /// holds a locked page for an outstanding `read` until that read is
    /// answered; drop the answer and the page — and every later reader of it —
    /// wedges for good, in an uninterruptible sleep no signal can clear. This is
    /// the one that hung Nautilus: readahead reads left in flight when a handle
    /// closed were abandoned without a reply, and the locked pages never came
    /// back. So the reply is sent as [`Failure::Interrupted`] rather than
    /// dropped.
    ///
    /// Giving up the transfer is a *second*, independent effect — a dead
    /// reader's download is waste over a metered link — and it fires only when
    /// this was the last one waiting. It is a request and not an act: the step
    /// already running may have a side effect that has to finish and be undone
    /// rather than be cut off, so the flow gives up at its next boundary.
    ///
    /// Returns the answer to deliver, or nothing when the request was already
    /// gone — which is how the caller tells a live request from one that had
    /// finished while the abandon message was on its way.
    pub fn abandon(&mut self, request: RequestId) -> Vec<Action> {
        let mut actions = self.abandon_request(request);
        self.release_ended(&mut actions);
        actions
    }

    fn abandon_request(&mut self, request: RequestId) -> Vec<Action> {
        for (object, busy) in &mut self.busy {
            // Riding along on the running flow.
            if let Some(i) = busy.flow.waiters.iter().position(|w| *w == request) {
                busy.flow.waiters.remove(i);
                if busy.flow.waiters.is_empty() {
                    busy.flow.abort = true;
                }
                return vec![answer_interrupted(*object, request)];
            }
            // Queued behind the running flow, never started — still parked, so
            // still owed an answer.
            if let Some(i) = busy.queue.iter().position(|r| r.id == request) {
                // A hand-over that never got to run still has its parent parked
                // on it, and nothing else would ever let that parent go.
                if let Some(parent) = busy
                    .queue
                    .remove(i)
                    .and_then(|r| handed_over_from(&r.intent))
                {
                    self.releases.push(parent);
                }
                return vec![answer_interrupted(*object, request)];
            }
        }
        Vec::new()
    }

    /// A step finished.
    pub fn on_completion(&mut self, object: ObjectId, completion: Completion) -> Vec<Action> {
        let mut actions = self.completion(object, completion);
        self.release_ended(&mut actions);
        actions
    }

    fn completion(&mut self, object: ObjectId, completion: Completion) -> Vec<Action> {
        let Some(busy) = self.busy.remove(&object) else {
            // Nothing is running for this object. Reachable only if an executor
            // answers twice; dropping it is the harmless reading.
            return Vec::new();
        };
        let Busy {
            mut flow,
            outstanding,
            awaiting: _,
            queue,
        } = busy;

        // A step whose decision depends on another object's running upload waits
        // for it: put everything back and run the step again afterwards.
        if let Some(other) = self.upload_to_await(&flow, &completion) {
            self.busy.insert(
                object,
                Busy {
                    flow,
                    outstanding,
                    awaiting: Some(other),
                    queue,
                },
            );
            return Vec::new();
        }

        // Record what the finished step changed about the buffer *before*
        // deciding what comes next, so the decision sees the world as it is.
        if let Some(job) = outstanding {
            self.apply_to_registry(&job, &flow.intent, &completion, &flow.carry.node);
        }

        let replaced = match &completion {
            Completion::Replaced { object, .. } => Some(*object),
            _ => None,
        };
        if let Completion::Target { node, base } = &completion {
            flow.carry.target_base = self.replaced_version(node.id, base);
        }
        let facts = self.registry.facts(object);
        let (flow, next) = advance(flow, completion, &facts);
        let mut actions = Vec::new();
        if let Some(replaced) = replaced {
            // Its row is gone, so nothing will ask for its buffer again. A publish
            // is what lets go of the buffer of a file that is gone — behind an
            // upload still reading it, where there is one. Ahead of the answer:
            // the next file created may be given the same number.
            actions.push(Action::Schedule {
                object: replaced,
                intent: Intent::Publish,
            });
        }
        actions.extend(self.settle(object, flow, next, queue));
        actions
    }

    /// Whose upload, or rename, has to end before `flow` may act on `completion`,
    /// if any.
    ///
    /// One document on the server can be two objects here for a while: the file
    /// that held the name, still uploading, and the one a rename just put in its
    /// place — two quick saves in an editor are exactly that. The version either
    /// may assert is settled only when the running upload has landed.
    ///
    /// And the other way round: a rename is sending the newer save while an owed
    /// upload of the older one is due again, which would take the name first or
    /// end up beside it as a conflict. A rename that has got that far waits for
    /// nobody, so the two cannot wait for each other.
    fn upload_to_await(&self, flow: &Flow, completion: &Completion) -> Option<ObjectId> {
        if flow.abort {
            return None;
        }
        if let (Step::PubSize, Completion::Size(_)) = (flow.step, completion) {
            let replacing = |busy: &Busy| {
                matches!(&busy.outstanding,
                    Some(Job::ReplaceRemote { target, .. }) if *target == flow.object)
            };
            if let Some((by, _)) = self.busy.iter().find(|(_, busy)| replacing(busy)) {
                return Some(*by);
            }
        }
        let other = match (flow.step, completion) {
            // About to upload, under a name it took over. The save itself is
            // committed and answered already, so this holds up nobody.
            (Step::PubSize, Completion::Size(_)) => self
                .successors
                .iter()
                .find(|(_, by)| **by == flow.object)
                .map(|(replaced, _)| *replaced)?,
            // About to update a document on the server.
            (Step::RelTarget, Completion::Target { node: target, .. })
                if flow.carry.node.materialised && target.found && target.id != flow.object =>
            {
                target.id
            }
            _ => return None,
        };
        self.is_uploading(other).then_some(other)
    }

    fn is_uploading(&self, object: ObjectId) -> bool {
        self.busy
            .get(&object)
            .is_some_and(|b| matches!(b.flow.intent, Intent::Publish))
    }

    /// The version a file taking the place of `object` replaces, where the state
    /// says `etag`.
    ///
    /// An edit still open there knows better than the state, which may since have
    /// learnt of a newer version. That includes an edit made from no version at
    /// all: a new file of ours, whose name somebody else's file has met.
    fn replaced_version(&self, object: ObjectId, etag: &str) -> String {
        let open = self.registry.facts(object);
        if open.buffer_open {
            open.base_etag
        } else {
            etag.to_string()
        }
    }

    /// Whoever took over `object`'s name — directly or through another file that
    /// did — now replaces the version `etag`.
    fn rebase_successors(&mut self, object: ObjectId, etag: &str) {
        let mut replaced = object;
        while let Some(by) = self.successors.get(&replaced).copied() {
            self.registry.set_base_etag(by, etag);
            replaced = by;
        }
    }

    /// Start a request on an idle object.
    fn begin(&mut self, request: Request) -> Vec<Action> {
        let object = request.object;
        let facts = self.registry.facts(object);
        let (flow, next) = start(object, request.intent, request.id, &facts);
        self.settle(object, flow, next, VecDeque::new())
    }

    /// Start a read-only metadata read beside a busy object (see
    /// [`Action::ReadBeside`]). `Stat` and `State` are single-step — one read
    /// job, then the answer — so the flow is parked by request id and finished
    /// by [`on_beside`](Self::on_beside), never entering `busy`.
    fn begin_beside(&mut self, request: Request) -> Vec<Action> {
        let object = request.object;
        let facts = self.registry.facts(object);
        let id = request.id;
        let (flow, next) = start(object, request.intent, id, &facts);
        if let Next::Do(job) = next {
            self.beside.insert(id, flow);
            return vec![Action::ReadBeside {
                object,
                job,
                request: id,
            }];
        }
        // Stat/State always start with a Do; nothing else routes here. Stay
        // total by settling it as an ordinary flow rather than dropping it.
        self.settle(object, flow, next, VecDeque::new())
    }

    /// A beside read finished: advance its one step to the answer and drop it.
    ///
    /// Returns the outcome for the single request it answers; the caller pairs
    /// that with the payload the read produced (a beside read carries its own
    /// payload, never the object-keyed one the busy flow may hold).
    pub fn on_beside(&mut self, request: RequestId, completion: Completion) -> Outcome {
        let Some(flow) = self.beside.remove(&request) else {
            // Already answered or gone — a stray completion with no one waiting.
            return Outcome::Failed(Failure::Interrupted);
        };
        let facts = self.registry.facts(flow.object);
        let (_flow, next) = advance(flow, completion, &facts);
        match next {
            Next::Fail(f) => Outcome::Failed(f),
            // Done. A single-step read yields neither another Do nor AnswerThen.
            _ => Outcome::Ok,
        }
    }

    /// Turn a [`Next`] into actions, releasing the object and starting whatever
    /// queued behind it when the flow ends.
    fn settle(
        &mut self,
        object: ObjectId,
        flow: Flow,
        next: Next,
        mut queue: VecDeque<Request>,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut flow = flow;
        let mut next = next;

        loop {
            match next {
                Next::Do(job) => {
                    actions.push(Action::Dispatch {
                        object,
                        job: job.clone(),
                    });
                    self.busy.insert(
                        object,
                        Busy {
                            flow,
                            outstanding: Some(job),
                            awaiting: None,
                            queue,
                        },
                    );
                    return actions;
                }
                Next::AnswerThen(job) => {
                    // Asynchronous (the default): the change is durable, so
                    // answer everyone waiting now, with success, and keep the
                    // object busy with this job and nobody waiting — the upload
                    // runs on in the background.
                    //
                    // Synchronous (the fallback): keep the waiters. They are
                    // answered when the whole flow ends, so `flush` waits for the
                    // upload and reports its real result, success or failure.
                    if self.async_upload && !flow.waiters.is_empty() {
                        actions.push(Action::Answer {
                            object,
                            requests: std::mem::take(&mut flow.waiters),
                            outcome: Outcome::Ok,
                        });
                    }
                    actions.push(Action::Dispatch {
                        object,
                        job: job.clone(),
                    });
                    self.busy.insert(
                        object,
                        Busy {
                            flow,
                            outstanding: Some(job),
                            awaiting: None,
                            queue,
                        },
                    );
                    return actions;
                }
                Next::Handoff { object: to, intent } => {
                    debug_assert_ne!(to, object, "a hand-over goes to another object");
                    // Park this flow — busy, nothing outstanding — until the
                    // hand-over ends (`release_parked`). For a rename or a delete
                    // that keeps the directory occupied for the whole operation,
                    // which is what keeps a background refresh from reconciling a
                    // listing taken halfway through it.
                    let waiters = std::mem::take(&mut flow.waiters);
                    self.busy.insert(
                        object,
                        Busy {
                            flow,
                            outstanding: None,
                            awaiting: None,
                            queue,
                        },
                    );
                    // The waiters travel under their own tickets, so they are
                    // answered by the flow that actually does the work — once
                    // `to` gets round to it, behind whatever it is already doing.
                    if waiters.is_empty() {
                        actions.push(Action::Schedule { object: to, intent });
                    } else {
                        for id in waiters {
                            actions.extend(self.request(Request {
                                id,
                                object: to,
                                intent: intent.clone(),
                            }));
                        }
                    }
                    return actions;
                }
                Next::Done | Next::Fail(_) | Next::Abandoned => {
                    // Abandoned normally answers nobody — the flow was given up
                    // *because* whoever wanted it is gone. Anyone still waiting
                    // is therefore not covered by that reasoning and is still
                    // owed a reply: dropping it leaves the kernel holding a
                    // locked page for good (see [`Self::abandon`]). Interrupted
                    // is the honest outcome — the work was given up, not done.
                    if let Some(outcome) = match next {
                        Next::Done => Some(Outcome::Ok),
                        Next::Fail(f) => Some(Outcome::Failed(f)),
                        Next::Abandoned => Some(Outcome::Failed(Failure::Interrupted)),
                        Next::Do(_) | Next::AnswerThen(_) | Next::Handoff { .. } => None,
                    } {
                        if !flow.waiters.is_empty() {
                            actions.push(Action::Answer {
                                object,
                                requests: flow.waiters.clone(),
                                outcome,
                            });
                        }
                    }
                    // A file that was renamed before it ever reached the
                    // server has to be published under its new name — the
                    // office-suite atomic save. Scheduled rather than chained,
                    // because a failed upload must not fail the rename: the
                    // local rename is already committed, and reporting failure
                    // would tell the kernel it never happened.
                    //
                    // And for an edit that has just landed in place of a file on
                    // the server, a publish is what lets go of its buffer.
                    if matches!(flow.intent, Intent::Relocate { .. })
                        && (!flow.carry.node.materialised || flow.carry.landed)
                        && flow.carry.node.id != ObjectId::default()
                    {
                        actions.push(Action::Schedule {
                            object: flow.carry.node.id,
                            intent: Intent::Publish,
                        });
                    }
                    // The server's listing of the directory has changed under a
                    // name we already knew: a document was updated, possibly with
                    // a conflicted copy beside it, or something unknown was in the
                    // way. Show it, now that the directory is free to be listed.
                    if let Intent::Relocate { to_parent, .. } = &flow.intent {
                        if flow.carry.replaced || next == Next::Fail(Failure::Exists) {
                            actions.push(Action::Refresh { object: *to_parent });
                        }
                    }
                    if matches!(flow.intent, Intent::Publish | Intent::Relocate { .. }) {
                        self.uploads_ended.push(object);
                    }
                    // A hand-over ending — however it ended — releases the
                    // directory parked on it.
                    if let Some(parent) = handed_over_from(&flow.intent) {
                        self.releases.push(parent);
                    }
                    // A listing that was served past its revalidation interval
                    // owes the next caller a fresher one — beside the machine,
                    // never in front of the next caller. See [`Action::Refresh`].
                    if matches!(flow.intent, Intent::Enumerate) && flow.carry.node.listing_stale {
                        actions.push(Action::Refresh { object });
                    }
                    // The object is idle. Start the next queued request, which
                    // may itself finish without a job — hence the loop rather
                    // than a recursive call.
                    let Some(request) = queue.pop_front() else {
                        return actions;
                    };
                    let facts = self.registry.facts(object);
                    let (f, n) = start(object, request.intent, request.id, &facts);
                    flow = f;
                    next = n;
                }
            }
        }
    }

    /// Release every parent whose hand-over ended during this entry point, and
    /// every step that awaited an upload which did.
    ///
    /// A loop, not a single pass: releasing a parent starts whatever queued
    /// behind it, and that may itself end a hand-over.
    fn release_ended(&mut self, actions: &mut Vec<Action>) {
        loop {
            if let Some(parent) = self.releases.pop() {
                actions.extend(self.release_parked(parent));
            } else if let Some(object) = self.uploads_ended.pop() {
                self.resume_after_upload(object, actions);
            } else {
                return;
            }
        }
    }

    /// Hand out the jobs that were held back until `object`'s upload or rename
    /// ended.
    fn resume_after_upload(&mut self, object: ObjectId, actions: &mut Vec<Action>) {
        if self.is_uploading(object) {
            return; // another one was queued behind it; its end comes here too
        }
        self.successors.remove(&object);
        for (waiting, busy) in &mut self.busy {
            if busy.awaiting == Some(object) {
                busy.awaiting = None;
                if let Some(job) = &busy.outstanding {
                    actions.push(Action::Dispatch {
                        object: *waiting,
                        job: job.clone(),
                    });
                }
            }
        }
    }

    /// End the flow `parent` is parked on and start whatever queued behind it.
    ///
    /// Only a flow parked on a hand-over is ended here — anything else running
    /// for that object is not ours to cut short, so a release that finds none
    /// does nothing. Its waiters left with the hand-over, so ending it answers
    /// nobody; they are answered by the flow that did the work.
    fn release_parked(&mut self, parent: ObjectId) -> Vec<Action> {
        let parked = self
            .busy
            .get(&parent)
            .is_some_and(|b| b.flow.step == Step::Handover && b.outstanding.is_none());
        if !parked {
            return Vec::new();
        }
        let Busy { flow, queue, .. } = self.busy.remove(&parent).expect("checked just above");
        self.settle(parent, flow, Next::Done, queue)
    }

    /// What a finished step means for the buffer bookkeeping.
    ///
    /// The machine is the authority on whether an object is dirty (see
    /// [`crate::registry`]), so this is where that authority is exercised — one
    /// place, driven by the job that actually completed rather than by what we
    /// hoped it would do.
    fn apply_to_registry(
        &mut self,
        job: &Job,
        intent: &Intent,
        completion: &Completion,
        node: &NodeFacts,
    ) {
        if matches!(completion, Completion::Failed(_)) {
            return; // a step that failed changed nothing
        }
        match job {
            Job::CreateBuffer { object } | Job::HydrateBuffer { object } => {
                // The version the buffer is based on — what a later upload
                // asserts, and what tells a conflict from an ordinary save.
                let mut buffer = Buffer::new(if node.materialised {
                    on_server(&node.etag).to_string()
                } else {
                    String::new()
                });
                buffer.ignored = node.ignored;
                // A newly created object is a pending change even with no bytes
                // yet, so `touch` alone still publishes it.
                buffer.dirty = matches!(intent, Intent::Materialise { .. });
                self.registry.open(*object, buffer);
            }
            Job::WriteBuffer { object, .. } | Job::TruncateBuffer { object, .. } => {
                self.registry.mark_dirty(*object);
            }
            // The timestamp is recorded in the state *and* handed to the buffer,
            // so it travels with the upload as `X-OC-Mtime` rather than costing
            // the server a second round-trip afterwards.
            Job::RecordMtime { object, mtime } => {
                self.registry.set_pending_mtime(*object, *mtime);
            }
            Job::DiscardBuffer { object, .. } => {
                self.registry.close(*object);
            }
            // The upload landed: the buffer's content is on the server as this
            // version now. If a later step fails and the buffer is kept, the
            // next upload is based on it — not on the empty "never there" a new
            // file started from, which would collide with our own file.
            //
            // Not after a rename onto a server file: `ReplaceRemote` below has
            // settled the base there, and the row's version may be somebody else's.
            Job::RecordVersion { .. } if matches!(intent, Intent::Relocate { .. }) => {}
            Job::RecordVersion { object, etag, .. } => {
                self.registry.set_base_etag(*object, on_server(etag));
                self.rebase_successors(*object, on_server(etag));
            }
            // The object is about to be the target. The next upload of its edit
            // rests on our bytes having landed there — or, after a conflict, still
            // on the version that was replaced in vain: claiming the one the server
            // holds now would overwrite it with an edit that never saw it.
            Job::ReplaceRemote {
                object,
                precondition,
                edit_of: Some(_),
                ..
            } => {
                let base = match (completion, precondition) {
                    (Completion::Uploaded { etag, .. }, _) => on_server(etag),
                    (_, Precondition::Match(etag)) => etag,
                    _ => "",
                };
                self.registry.set_base_etag(*object, base);
                if matches!(completion, Completion::Uploaded { .. }) {
                    self.registry.mark_clean(*object);
                }
            }
            // A buffer without an edit is a copy of what this file held before; the
            // worker has removed it.
            Job::ReplaceRemote {
                object,
                edit_of: None,
                ..
            } => {
                self.registry.close(*object);
            }
            // A local file took over a document's name. Its upload replaces that
            // document, so it rests on the version the document was at — or it
            // would overwrite any other version just as readily.
            Job::MoveRows { object, .. } if !node.materialised => {
                if let Completion::Replaced {
                    object: replaced,
                    etag,
                } = completion
                {
                    let base = self.replaced_version(*replaced, etag);
                    self.registry.set_base_etag(*object, &base);
                    if self.is_uploading(*replaced) {
                        self.successors.insert(*replaced, *object);
                    }
                }
            }
            Job::ReadNode { .. }
            | Job::ReadChildren { .. }
            | Job::ReadBuffer { .. }
            | Job::ReadBlob { .. }
            | Job::FetchRange { .. }
            | Job::ListRemote { .. }
            | Job::BufferSize { .. }
            | Job::Upload { .. }
            | Job::ResolveConflict { .. }
            | Job::StoreBlob { .. }
            | Job::HydrateCache { .. }
            | Job::InsertNode { .. }
            | Job::CreateRemoteDir { .. }
            | Job::DeleteRemote { .. }
            | Job::MoveRemote { .. }
            | Job::RemoveRows { .. }
            | Job::MoveRows { .. }
            | Job::MarkPending { .. }
            | Job::ClearPending { .. }
            | Job::SetUploadError { .. }
            | Job::SetUploadLocked { .. }
            // The executable bit is state only: it travels with no upload.
            | Job::RecordExec { .. }
            | Job::ReadChild { .. }
            | Job::ReadTarget { .. }
            | Job::ReadState { .. } => {}
        }
    }
}

/// The base of an edit of a file that is on the server at version `etag`, which
/// the server may not have named.
fn on_server(etag: &str) -> &str {
    if etag.is_empty() {
        UNKNOWN_VERSION
    } else {
        etag
    }
}
