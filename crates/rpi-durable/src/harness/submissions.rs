//! Durable submission admission, waits, and withdrawal (port of
//! `packages/durable/src/harness/submissions.ts` @ `fb0fe823`,
//! v1.7.0; first ported @ `b4afdddf`, v1.5.2).
//!
//! A submission is the durable hand-off between a host and a conversation: an
//! *input* may start a run, a *write* appends a passive entry. Admission is one
//! commit: a known request ID returns its existing submission without writing, a
//! busy conversation queues the submission in `pi.inbox` (or rejects
//! `whenBusy: "reject"` input with `ConversationBusy`), and an idle conversation
//! places it directly. Waits register on the session line so no settling
//! publication can fall between the check and the registration.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

use crate::chord::context::{Context, TELEMETRY_CONTEXT_KEY, with_context_value};
use crate::chord::json::{JsonObject, JsonValue};
use crate::chord::telemetry::TelemetryContext;
use crate::errors::StorageError;
use crate::harness::inbox::{
    INBOX_DOC, InboxItem, InboxState, QueueModes, apply_boundary, entry_to_json, has_queued_reset,
    is_display_only, is_stale, prepare_boundary, remove_inbox_item,
};
use crate::harness::live::LIVE_DOC;
use crate::harness::scheduler::SchedulerService;
use crate::harness::types::{
    InputSubmissionDraft, Submission, SubmissionAbort, SubmissionAbortResult, SubmissionDraft,
    WhenBusy, read_state, write_state,
};
use crate::harness::util::{WaitError, WaitFuture, Waiters, closed_error};
use crate::ids::{ConversationId, SubmissionId};
use crate::session::{
    DocOwner, NowFn, SessionError, SessionImpl, SessionResult, SubmissionSettlement, commit_fn,
};
use crate::types::SubmissionRecord;

/// Admission, waits, and withdrawal of the durable submissions of one Harness.
pub struct Submissions {
    session: Arc<SessionImpl>,
    scheduler: Arc<dyn SchedulerService>,
    telemetry: TelemetryContext,
    now: NowFn,
    queue_modes: Box<dyn Fn() -> QueueModes + Send + Sync>,
    resume: Arc<dyn Fn() + Send + Sync>,
    waiters: Waiters<SubmissionId, SubmissionRecord>,
    closed: Arc<AtomicBool>,
}

impl Submissions {
    /// Build the service and subscribe it to the session's publications and
    /// close. The `resume` callback enables scheduling; submitting or waiting
    /// asks for progress.
    pub fn open(
        session: Arc<SessionImpl>,
        scheduler: Arc<dyn SchedulerService>,
        telemetry: TelemetryContext,
        now: NowFn,
        queue_modes: Box<dyn Fn() -> QueueModes + Send + Sync>,
        resume: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        let submissions = Arc::new(Self {
            session,
            scheduler,
            telemetry,
            now,
            queue_modes,
            resume,
            waiters: Waiters::new(),
            closed: Arc::new(AtomicBool::new(false)),
        });
        let observe = Arc::clone(&submissions);
        // A component listener: a panic in it fails the Session, as upstream's
        // `observeCommits` does, instead of only being reported.
        submissions
            .session
            .subscribe_internal_commits(Arc::new(move |publication, _context| {
                observe.observe(publication);
            }));
        let closing = Arc::clone(&submissions);
        submissions.session.subscribe_close(Arc::new(move || {
            closing.closed.store(true, Ordering::SeqCst);
            let error = match closing.session.failure() {
                Some(cause) => WaitError::Failed(cause),
                None => closed_error(),
            };
            closing.waiters.reject_all(error);
        }));
        submissions
    }

    /// Admit a submission in one commit; see [`admit_submission`].
    pub async fn submit(
        self: &Arc<Self>,
        conversation_id: ConversationId,
        draft: SubmissionDraft,
        context: &Context,
    ) -> SessionResult<Arc<dyn Submission>> {
        (self.resume)();
        let is_input = !matches!(draft, SubmissionDraft::Write(_));
        let parent = if is_input {
            self.telemetry.clone()
        } else {
            context.telemetry()
        };
        let mut links = Vec::new();
        if is_input && let Some(carrier) = context.telemetry().inject() {
            links.push(carrier);
        }
        let span = parent.start_span(
            "pi.durable.submit",
            serde_json::json!({
                "submission.type": if is_input { "input" } else { "write" },
                "conversation.id": conversation_id.get(),
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
            links,
        );
        let span_context = with_context_value(&TELEMETRY_CONTEXT_KEY, span.context(), context);
        let scheduler = Arc::clone(&self.scheduler);
        let now = (self.now)();
        let modes = (self.queue_modes)();
        let admitted = self
            .session
            .commit_with(
                commit_fn(move |tx| {
                    let scheduler = Arc::clone(&scheduler);
                    let draft = draft.clone();
                    Box::pin(async move {
                        admit(tx, conversation_id, &draft, now, modes, &*scheduler).await
                    })
                }),
                &span_context,
                None,
            )
            .await;
        let admission = match admitted {
            Ok(admission) => admission,
            Err(error) => {
                // Error text may contain caller content: record only the status.
                span.set_status("error", None);
                span.end(JsonObject::new());
                return Err(error);
            }
        };
        let id = admission.id;
        span.set_attributes(
            serde_json::json!({ "submission.id": id.get(), "result": admission.status })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        span.end(JsonObject::new());
        Ok(Arc::new(SubmissionHandle {
            id,
            submissions: Arc::clone(self),
        }))
    }

    /// Handle for an existing submission, or `None`.
    pub async fn get(
        self: &Arc<Self>,
        id: SubmissionId,
        context: &Context,
    ) -> SessionResult<Option<Arc<dyn Submission>>> {
        let session = Arc::clone(&self.session);
        let job_session = Arc::clone(&session);
        let read_context = context.clone();
        let record = session
            .read_on_line(move || {
                Box::pin(
                    async move { Ok(job_session.storage().submission(id, &read_context).await?) },
                )
            })
            .await?;
        Ok(record.map(|record| {
            Arc::new(SubmissionHandle {
                id: record.id(),
                submissions: Arc::clone(self),
            }) as Arc<dyn Submission>
        }))
    }

    /// The committed record, or an error when it does not exist.
    pub async fn status(
        &self,
        id: SubmissionId,
        context: &Context,
    ) -> SessionResult<SubmissionRecord> {
        let session = Arc::clone(&self.session);
        let job_session = Arc::clone(&session);
        let read_context = context.clone();
        let record = session
            .read_on_line(move || {
                Box::pin(
                    async move { Ok(job_session.storage().submission(id, &read_context).await?) },
                )
            })
            .await?;
        record
            .map(|record| (*record).clone())
            .ok_or_else(|| SessionError::message(format!("Submission {id} does not exist")))
    }

    /// Resolve when the submission reaches a terminal status.
    pub async fn wait(
        &self,
        id: SubmissionId,
        context: &Context,
    ) -> SessionResult<SubmissionRecord> {
        (self.resume)();
        // Check and register on the line so no settling publication falls between them.
        // FORM: upstream returns a promise; the port returns a `WaitFuture` from the
        // line job and awaits it after the line releases.
        let session = Arc::clone(&self.session);
        let job_session = Arc::clone(&session);
        let waiters = self.waiters.clone();
        let closed = Arc::clone(&self.closed);
        let read_context = context.clone();
        let found: SessionResult<WaitFuture<SubmissionRecord>> = session
            .read_on_line(move || {
                let waiters = waiters.clone();
                let closed = Arc::clone(&closed);
                let read_context = read_context.clone();
                let job_session = Arc::clone(&job_session);
                Box::pin(async move {
                    let record = job_session.storage().submission(id, &read_context).await?;
                    let Some(record) = record else {
                        return Err(SessionError::message(format!(
                            "Submission {id} does not exist"
                        )));
                    };
                    if is_settled(&record) {
                        let record = (*record).clone();
                        return Ok(
                            Box::pin(async move { Ok(record) }) as WaitFuture<SubmissionRecord>
                        );
                    }
                    // Close rejects registered waiters synchronously and may begin during the read.
                    if closed.load(Ordering::SeqCst) {
                        return Err(closed_error().into());
                    }
                    Ok(waiters.add(id, &read_context))
                })
            })
            .await;
        found?.await.map_err(Into::into)
    }

    /// Withdraw a queued submission and remove its inbox item; placed inputs and
    /// settled submissions are reported.
    pub async fn abort(
        &self,
        id: SubmissionId,
        context: &Context,
        conversation_id: Option<ConversationId>,
    ) -> SessionResult<SubmissionAbortResult> {
        self.session
            .commit_with(
                commit_fn(move |tx| {
                    Box::pin(async move {
                        let record = tx.submission(id).await?;
                        let Some(record) = record else {
                            return Ok(SubmissionAbortResult::NotFound);
                        };
                        if conversation_id.is_some_and(|want| want != record.conversation_id()) {
                            return Ok(SubmissionAbortResult::NotFound);
                        }
                        if record.status() == "queued" {
                            tx.settle_submission(
                                id,
                                SubmissionSettlement::Unanswered {
                                    reason: "aborted".to_string(),
                                    detail: None,
                                },
                            )?;
                            remove_inbox_item(tx, record.conversation_id(), id).await?;
                            return Ok(SubmissionAbortResult::Aborted);
                        }
                        Ok(if record.status() == "placed" {
                            SubmissionAbortResult::AlreadyPlaced
                        } else {
                            SubmissionAbortResult::Settled
                        })
                    })
                }),
                context,
                None,
            )
            .await
    }

    fn observe(&self, publication: &crate::session::CommitPublication) {
        for change in &publication.changes {
            if let crate::session::CommitChange::Table(crate::types::StorageWrite::Submission {
                value,
            }) = change
                && is_settled(value)
            {
                self.waiters.resolve(value.id(), value.clone());
            }
        }
    }
}

impl From<WaitError> for SessionError {
    fn from(error: WaitError) -> Self {
        match error {
            WaitError::Aborted => SessionError::Aborted,
            WaitError::Closed => SessionError::Closed,
            WaitError::Failed(cause) => SessionError::Failed { cause },
        }
    }
}

impl Submissions {
    /// Admit a submission inside a caller's commit (upstream `Submissions.admit(tx, id, draft)`).
    pub async fn admit_in(
        &self,
        tx: &mut crate::session::Transaction,
        conversation_id: ConversationId,
        draft: &SubmissionDraft,
    ) -> SessionResult<SubmissionId> {
        let now = (self.now)();
        let modes = (self.queue_modes)();
        admit_submission(
            tx,
            conversation_id,
            draft,
            now,
            modes,
            self.scheduler.as_ref(),
        )
        .await
    }
}

/// A terminal submission (`done` or `unanswered`), as [`crate::signals::is_settled`].
pub fn is_settled(record: &SubmissionRecord) -> bool {
    crate::signals::is_settled(record)
}

/// Awaitable host object for one durably admitted submission.
pub struct SubmissionHandle {
    id: SubmissionId,
    submissions: Arc<Submissions>,
}

#[async_trait]
impl Submission for SubmissionHandle {
    fn id(&self) -> SubmissionId {
        self.id
    }

    async fn status(&self, context: &Context) -> SessionResult<SubmissionRecord> {
        self.submissions.status(self.id, context).await
    }

    async fn wait(&self, context: &Context) -> SessionResult<SubmissionRecord> {
        self.submissions.wait(self.id, context).await
    }

    async fn abort(&self, context: &Context) -> SessionResult<SubmissionAbort> {
        match self.submissions.abort(self.id, context, None).await? {
            SubmissionAbortResult::Aborted => Ok(SubmissionAbort::Aborted),
            SubmissionAbortResult::AlreadyPlaced => Ok(SubmissionAbort::AlreadyPlaced),
            SubmissionAbortResult::Settled => Ok(SubmissionAbort::Settled),
            SubmissionAbortResult::NotFound => Err(SessionError::message(format!(
                "Submission {} does not exist",
                self.id
            ))),
        }
    }
}

/// One admission's identity and its status at admission time.
#[derive(Debug, Clone, Copy)]
struct Admission {
    id: SubmissionId,
    status: &'static str,
}

/// Admit a submission inside a commit; `Conversation.submit()` and
/// conversation-owned compactions share it. A known request ID returns its
/// existing submission without writing. A busy conversation queues it in
/// `pi.inbox`, or rejects `whenBusy: "reject"` input with `ConversationBusy`. An
/// idle conversation with queued items queues it behind them and runs a final
/// boundary. Otherwise idle input places a user entry and starts a run, and an
/// idle write appends its entry and settles `done`, or `stale` when its head
/// reaches before the active range.
pub async fn admit_submission(
    tx: &mut crate::session::Transaction,
    conversation_id: ConversationId,
    draft: &SubmissionDraft,
    now: f64,
    queue_modes: QueueModes,
    scheduler: &dyn SchedulerService,
) -> SessionResult<SubmissionId> {
    Ok(
        admit(tx, conversation_id, draft, now, queue_modes, scheduler)
            .await?
            .id,
    )
}

async fn admit(
    tx: &mut crate::session::Transaction,
    conversation_id: ConversationId,
    draft: &SubmissionDraft,
    now: f64,
    queue_modes: QueueModes,
    scheduler: &dyn SchedulerService,
) -> SessionResult<Admission> {
    if let SubmissionDraft::Input(InputSubmissionDraft {
        entry: Some(entry), ..
    }) = draft
    {
        check_input_entry(entry)?;
    }
    let (request_id, notify, record_type) = match draft {
        SubmissionDraft::Input(input) => {
            (input.request_id.as_deref(), input.notify.clone(), "input")
        }
        SubmissionDraft::Continue(continuation) => (
            continuation.request_id.as_deref(),
            continuation.notify.clone(),
            "continue",
        ),
        SubmissionDraft::Write(write) => {
            (write.request_id.as_deref(), write.notify.clone(), "write")
        }
    };
    let is_write = record_type == "write";
    if let Some(request_id) = request_id
        && let Some(existing) = tx
            .submission_by_request(conversation_id, request_id)
            .await?
    {
        let existing_type = match &existing {
            SubmissionRecord::Input { .. } => "input",
            SubmissionRecord::Continue { .. } => "continue",
            SubmissionRecord::Write { .. } => "write",
        };
        if existing_type != record_type {
            return Err(SessionError::message(format!(
                "Request {request_id} already identifies a submission of type {existing_type}"
            )));
        }
        return Ok(Admission {
            id: existing.id(),
            status: if existing.status() == "unanswered" {
                "done"
            } else {
                existing.status()
            },
        });
    }
    // A display-only write changes nothing the model sees: append it at once,
    // busy or not. Only a queued reset holds it back, so it lands after the
    // reset instead of before it in the context the reset ends.
    if let SubmissionDraft::Write(write) = draft
        && is_display_only(&write.entry)
    {
        let inbox = tx
            .doc(&INBOX_DOC, DocOwner::Conversation(conversation_id), None)
            .await?;
        let state: InboxState = read_state(&inbox)?;
        if !has_queued_reset(&state.items) {
            let entry = tx
                .append_entry(conversation_id, write.entry.clone())
                .await?;
            let record = tx
                .create_submission(crate::session::SubmissionCreate::Write {
                    conversation_id,
                    request_id: request_id.map(str::to_string),
                    notify,
                })
                .await?;
            tx.place_submission(record.id(), entry.id)?;
            return Ok(Admission {
                id: record.id(),
                status: "done",
            });
        }
    }
    let live = tx
        .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
        .await?;
    let busy = live_is_busy(&live)?;
    if busy
        && let SubmissionDraft::Input(InputSubmissionDraft {
            when_busy: Some(WhenBusy::Steer),
            ..
        }) = draft
        && let Ok(run) = crate::harness::types::read_state::<crate::harness::live::LiveState>(&live)
        && let Some(run) = run.run
        && let Some(record) = tx.task(run.task_id).await?
        && let Some(trace) = record.trace
    {
        tx.telemetry().add_link(JsonValue::Object(trace));
    }
    if busy
        && let SubmissionDraft::Input(InputSubmissionDraft {
            when_busy: Some(WhenBusy::Reject),
            ..
        }) = draft
    {
        return Err(StorageError::ConversationBusy(conversation_id).into());
    }
    if busy && matches!(draft, SubmissionDraft::Continue(_)) {
        return Err(StorageError::ConversationBusy(conversation_id).into());
    }
    if !busy
        && let SubmissionDraft::Input(InputSubmissionDraft {
            when_idle: Some(crate::harness::types::WhenIdle::Reject),
            ..
        }) = draft
    {
        return Err(StorageError::ConversationIdle(conversation_id).into());
    }
    // A boundary reads the table, so it is prepared before the first table write;
    // a busy one needs none.
    let mut boundary = if busy {
        None
    } else {
        Some(prepare_boundary(tx, conversation_id, queue_modes).await?)
    };
    if matches!(draft, SubmissionDraft::Continue(_)) {
        let boundary = boundary
            .take()
            .ok_or_else(|| SessionError::message("Continue boundary disappeared"))?;
        let record = tx
            .create_submission(crate::session::SubmissionCreate::Continue {
                conversation_id,
                request_id: request_id.map(str::to_string),
                notify,
            })
            .await?;
        let result =
            apply_boundary(tx, boundary, crate::harness::inbox::BoundaryAt::Final, now).await?;
        let failed_first =
            crate::harness::types::read_state::<crate::harness::live::LiveState>(&live)?
                .run_failure
                .and_then(|failure| failure.first);
        let mut inputs = result.users;
        inputs.push(record.id());
        scheduler
            .start_run(
                tx,
                conversation_id,
                &live,
                inputs,
                failed_first.or(result.first),
            )
            .await?;
        return Ok(Admission {
            id: record.id(),
            status: "placed",
        });
    }
    let queued_items = match &boundary {
        Some(boundary) => {
            let state: InboxState = read_state(&boundary.inbox)?;
            !state.items.is_empty()
        }
        None => false,
    };
    if boundary.is_none() || queued_items {
        let create = match draft {
            SubmissionDraft::Input(_) => crate::session::SubmissionCreate::Input {
                conversation_id,
                request_id: request_id.map(str::to_string),
                notify,
            },
            SubmissionDraft::Continue(_) => crate::session::SubmissionCreate::Continue {
                conversation_id,
                request_id: request_id.map(str::to_string),
                notify,
            },
            SubmissionDraft::Write(_) => crate::session::SubmissionCreate::Write {
                conversation_id,
                request_id: request_id.map(str::to_string),
                notify,
            },
        };
        let record = tx.create_submission(create).await?;
        let id = record.id();
        // Hosts may leave optional fields `undefined`; drafts take strict JSON.
        let item = match draft {
            SubmissionDraft::Continue(_) => unreachable!("continue is never queued"),
            SubmissionDraft::Write(write) => InboxItem::Write {
                id,
                entry: entry_to_json(&write.entry),
            },
            SubmissionDraft::Input(input) => {
                let mode = match input.when_busy {
                    Some(WhenBusy::Steer) => "steer",
                    _ => "followUp",
                };
                let entry = input.entry.clone();
                let on_abort = input.on_abort;
                if mode == "steer" {
                    InboxItem::Steer {
                        id,
                        content: input.content.clone(),
                        entry,
                        on_abort,
                    }
                } else {
                    InboxItem::FollowUp {
                        id,
                        content: input.content.clone(),
                        entry,
                        on_abort,
                    }
                }
            }
        };
        push_item(tx, conversation_id, boundary.as_ref(), item).await?;
        let Some(boundary) = boundary else {
            return Ok(Admission {
                id,
                status: "queued",
            });
        };
        let result =
            apply_boundary(tx, boundary, crate::harness::inbox::BoundaryAt::Final, now).await?;
        let placed = !result.users.is_empty() && result.users.last() == Some(&id);
        if !result.users.is_empty() {
            scheduler
                .start_run(tx, conversation_id, &live, result.users, result.first)
                .await?;
        }
        return Ok(Admission {
            id,
            status: if is_write {
                "done"
            } else if placed {
                "placed"
            } else {
                "queued"
            },
        });
    }
    // Idle path.
    let boundary = boundary
        .take()
        .ok_or_else(|| SessionError::message("Boundary disappeared after preparation"))?;
    match draft {
        SubmissionDraft::Continue(_) => unreachable!("continue was admitted above"),
        SubmissionDraft::Write(write) => {
            if is_stale(&boundary, &write.entry) {
                let record = tx
                    .create_submission(crate::session::SubmissionCreate::Write {
                        conversation_id,
                        request_id: request_id.map(str::to_string),
                        notify,
                    })
                    .await?;
                tx.settle_submission(
                    record.id(),
                    SubmissionSettlement::Unanswered {
                        reason: "stale".to_string(),
                        detail: None,
                    },
                )?;
                return Ok(Admission {
                    id: record.id(),
                    status: "done",
                });
            }
            let entry = tx
                .append_entry(conversation_id, write.entry.clone())
                .await?;
            let record = tx
                .create_submission(crate::session::SubmissionCreate::Write {
                    conversation_id,
                    request_id: request_id.map(str::to_string),
                    notify,
                })
                .await?;
            tx.place_submission(record.id(), entry.id)?;
            Ok(Admission {
                id: record.id(),
                status: "done",
            })
        }
        SubmissionDraft::Input(input) => {
            let entry = append_user_entry(tx, conversation_id, input, now).await?;
            let record = tx
                .create_submission(crate::session::SubmissionCreate::Input {
                    conversation_id,
                    request_id: request_id.map(str::to_string),
                    notify,
                })
                .await?;
            tx.place_submission(record.id(), entry.id)?;
            scheduler
                .start_run(
                    tx,
                    conversation_id,
                    &live,
                    vec![record.id()],
                    Some(entry.id),
                )
                .await?;
            Ok(Admission {
                id: record.id(),
                status: "placed",
            })
        }
    }
}

/// Reject an input entry an untyped caller got wrong: its kind must be a
/// non-empty string. `pi.` kinds are pi core's by convention (spec section 12,
/// "Reserved `pi.` names"), not checked.
fn check_input_entry(entry: &crate::harness::types::InputEntry) -> SessionResult<()> {
    if entry.kind.is_empty() {
        return Err(SessionError::message(format!(
            "An input entry's kind must be a non-empty string, got {}",
            entry.kind
        )));
    }
    Ok(())
}

fn live_is_busy(live: &crate::session::DocDraft) -> SessionResult<bool> {
    let state: crate::harness::live::LiveState = read_state(live)?;
    Ok(state.run.is_some())
}

async fn append_user_entry(
    tx: &mut crate::session::Transaction,
    conversation_id: ConversationId,
    input: &InputSubmissionDraft,
    now: f64,
) -> SessionResult<crate::types::EntryRecord> {
    use rpi_ai::types::{Message, UserMessage, UserRole};
    let message = Message::User(UserMessage {
        role: UserRole::User,
        content: input.content.clone(),
        timestamp: now as i64,
    });
    let (kind, data) = match &input.entry {
        Some(entry) => (entry.kind.clone(), entry.data.clone()),
        None => (crate::entries::USER_ENTRY.to_string(), None),
    };
    let mut draft = crate::session::EntryDraft::new(kind);
    draft.model = Some(vec![message]);
    draft.data = data;
    tx.append_entry(conversation_id, draft).await
}

async fn push_item(
    tx: &mut crate::session::Transaction,
    conversation_id: ConversationId,
    boundary: Option<&crate::harness::inbox::Boundary>,
    item: InboxItem,
) -> SessionResult<()> {
    let draft = match boundary {
        Some(boundary) => boundary.inbox.clone(),
        None => {
            tx.doc(&INBOX_DOC, DocOwner::Conversation(conversation_id), None)
                .await?
        }
    };
    let mut state: InboxState = read_state(&draft)?;
    state.items.push(item);
    write_state(&draft, &state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::WriteSubmissionStatus;

    #[test]
    fn settled_predicate_matches_terminal_statuses() {
        use crate::ids::id_from_number;
        use crate::types::{InputSubmissionStatus, SubmissionRecord};
        let done = SubmissionRecord::Input {
            id: id_from_number(1),
            conversation_id: id_from_number(1),
            trace: None,
            request_id: None,
            notify: None,
            status: InputSubmissionStatus::Done {
                entry: id_from_number(1),
                answer: id_from_number(2),
            },
        };
        assert!(is_settled(&done));
        let queued = SubmissionRecord::Write {
            id: id_from_number(2),
            conversation_id: id_from_number(1),
            trace: None,
            request_id: None,
            notify: None,
            status: WriteSubmissionStatus::Queued,
        };
        assert!(!is_settled(&queued));
    }
}
