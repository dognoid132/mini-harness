use std::{
    fmt,
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    ConversationTurn, HarnessError, Result, SessionSettings, ToolCallOutcome,
    context_manager::{ContextManager, ContextSnapshot, HistoryItem, SummaryCandidate},
    model::{Model, ToolBatch},
    protocol::{ClientOp, Event, SessionFailure},
    round::{Phase, RoundId, RoundOutcome, RunningRound},
    tools::ToolSetup,
};

use self::store::{Change, StoredSession, ToolCompletion};

mod handler;
pub(crate) mod store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(uuid::Uuid);

impl SessionId {
    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        uuid::Uuid::parse_str(value).map(Self)
    }
}

pub(crate) struct Session {
    pub(crate) active_round: Mutex<Option<RunningRound>>,
    tx_event: mpsc::Sender<Event>,
    settings: Mutex<Arc<SessionSettings>>,
    history: Arc<Mutex<ContextManager>>,
    writes: mpsc::Sender<WriteMessage>,
    storage_failed: Arc<AtomicBool>,
    cleanup_failed: AtomicBool,
}

pub(crate) enum Submission {
    Client {
        op: ClientOp,
        reply: oneshot::Sender<Result<Option<RoundId>>>,
    },
    IsIdle(oneshot::Sender<bool>),
}

enum WriteMessage {
    Settings {
        settings: Arc<SessionSettings>,
        reply: oneshot::Sender<Result<()>>,
    },
    Commit {
        id: RoundId,
        change: Change,
        reply: oneshot::Sender<Result<Vec<ToolCompletion>>>,
    },
    Close,
}

fn process_write<T>(
    failed: &AtomicBool,
    reply: oneshot::Sender<Result<T>>,
    write: impl FnOnce() -> Result<T>,
) {
    let result = if failed.load(Ordering::Acquire) {
        Err(HarnessError::SessionStoreClosed)
    } else {
        write()
    };
    if result.is_err() {
        failed.store(true, Ordering::Release);
    }
    let _ = reply.send(result);
}

pub(crate) enum SessionStart {
    New(Box<SessionSettings>),
    Resume { id: SessionId, upgrade_build: bool },
}

pub(crate) struct SessionSpawnArgs<F> {
    pub(crate) services: F,
    pub(crate) store: store::SessionStore,
    pub(crate) start: SessionStart,
    pub(crate) rx_submission: mpsc::Receiver<Submission>,
    pub(crate) tx_event: mpsc::Sender<Event>,
}

pub(crate) struct InitializedSession {
    pub(crate) id: SessionId,
    pub(crate) session: Arc<Session>,
    pub(crate) worker: JoinHandle<Result<()>>,
    pub(crate) transcript: Vec<ConversationTurn>,
}

impl Session {
    pub(crate) async fn initialize<M: Model + 'static>(
        args: SessionSpawnArgs<impl FnOnce(&SessionSettings) -> Result<(Arc<M>, Arc<ToolSetup>)>>,
    ) -> Result<InitializedSession> {
        let SessionSpawnArgs {
            services,
            store,
            start,
            rx_submission,
            tx_event,
        } = args;
        let (mut stored, (model, tools)) = match start {
            SessionStart::New(settings) => {
                settings.validate()?;
                let services = services(&settings)?;
                (store.create(*settings).await?, services)
            }
            SessionStart::Resume { id, upgrade_build } => {
                let mut stored = store.load(id).await?;
                if upgrade_build {
                    stored.settings.exec.upgrade_legacy_build()?;
                }
                let services = services(&stored.settings)?;
                if upgrade_build {
                    stored = tokio::task::spawn_blocking(move || -> Result<_> {
                        stored.writer.save_settings(&stored.settings)?;
                        Ok(stored)
                    })
                    .await??;
                }
                (stored, services)
            }
        };
        let id = stored.writer.id();
        let transcript = std::mem::take(&mut stored.history.transcript);
        let (session, writer) = Self::new(stored, tx_event);
        let worker_session = Arc::clone(&session);
        let worker = tokio::spawn(async move {
            handler::submission_loop(Arc::clone(&worker_session), rx_submission, model, tools)
                .await;
            let _ = worker_session.writes.send(WriteMessage::Close).await;
            writer.await?;
            Ok(())
        });
        Ok(InitializedSession {
            id,
            session,
            worker,
            transcript,
        })
    }

    fn new(stored: StoredSession, tx_event: mpsc::Sender<Event>) -> (Arc<Self>, JoinHandle<()>) {
        let StoredSession {
            settings,
            history,
            summary,
            mut writer,
            ..
        } = stored;
        let (writes, mut pending) = mpsc::channel(16);
        let history = Arc::new(Mutex::new(ContextManager::restore(history, summary)));
        let storage_failed = Arc::new(AtomicBool::new(false));
        let writer_history = Arc::clone(&history);
        let writer_failed = Arc::clone(&storage_failed);
        let worker = tokio::task::spawn_blocking(move || {
            while let Some(message) = pending.blocking_recv() {
                match message {
                    WriteMessage::Commit { id, change, reply } => {
                        process_write(&writer_failed, reply, || {
                            let update = writer.apply(&id, change)?;
                            writer_history
                                .lock()
                                .expect("history mutex poisoned")
                                .apply(update.history);
                            Ok(update.tool_completions)
                        });
                    }
                    WriteMessage::Settings { settings, reply } => {
                        process_write(&writer_failed, reply, || writer.save_settings(&settings));
                    }
                    WriteMessage::Close => break,
                }
            }
        });
        (
            Arc::new(Self {
                active_round: Mutex::new(None),
                tx_event,
                settings: Mutex::new(Arc::new(settings)),
                history,
                writes,
                storage_failed,
                cleanup_failed: AtomicBool::new(false),
            }),
            worker,
        )
    }

    pub(crate) fn settings(&self) -> Arc<SessionSettings> {
        Arc::clone(&self.settings.lock().expect("settings mutex poisoned"))
    }

    async fn save_settings(&self, settings: SessionSettings) -> Result<()> {
        settings.validate()?;
        let settings = Arc::new(settings);
        let (reply, receipt) = oneshot::channel();
        self.writes
            .send(WriteMessage::Settings {
                settings: Arc::clone(&settings),
                reply,
            })
            .await
            .map_err(|_| HarnessError::SessionStoreClosed)?;
        receipt
            .await
            .map_err(|_| HarnessError::SessionStoreClosed)??;
        *self.settings.lock().expect("settings mutex poisoned") = settings;
        Ok(())
    }

    fn has_active_round(&self) -> bool {
        self.active_round
            .lock()
            .expect("active round mutex poisoned")
            .is_some()
    }

    pub(crate) fn failure(&self) -> Option<SessionFailure> {
        if self.storage_failed.load(Ordering::Acquire) || self.writes.is_closed() {
            Some(SessionFailure::Storage)
        } else if self.cleanup_failed.load(Ordering::Acquire) {
            Some(SessionFailure::Cleanup)
        } else {
            None
        }
    }

    pub(crate) fn block_after_cleanup_failure(&self) {
        self.cleanup_failed.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn history_snapshot(&self) -> Arc<Vec<HistoryItem>> {
        self.context_snapshot().items
    }

    pub(crate) fn context_snapshot(&self) -> ContextSnapshot {
        self.history
            .lock()
            .expect("history mutex poisoned")
            .snapshot()
    }

    async fn commit(&self, id: &RoundId, change: Change) -> Result<()> {
        self.write(id, change).await.map(|_| ())
    }

    async fn write(&self, id: &RoundId, change: Change) -> Result<Vec<ToolCompletion>> {
        let (reply, receipt) = oneshot::channel();
        self.writes
            .send(WriteMessage::Commit {
                id: id.clone(),
                change,
                reply,
            })
            .await
            .map_err(|_| HarnessError::SessionStoreClosed)?;
        receipt
            .await
            .map_err(|_| HarnessError::SessionStoreClosed)?
    }

    pub(crate) async fn record_tool_batch(
        &self,
        id: &RoundId,
        step: usize,
        batch: ToolBatch,
    ) -> Result<()> {
        self.commit(id, Change::ToolBatch { step, batch }).await
    }

    pub(crate) async fn record_tool_start(
        &self,
        id: &RoundId,
        step: usize,
        call_id: String,
    ) -> Result<()> {
        self.commit(id, Change::ToolStarted { step, call_id }).await
    }

    pub(crate) async fn record_tool_result(
        &self,
        id: &RoundId,
        step: usize,
        call_id: String,
        outcome: ToolCallOutcome,
        text: String,
    ) -> Result<()> {
        let completed = self
            .write(
                id,
                Change::ToolResult(ToolCompletion {
                    step,
                    call_id,
                    outcome,
                    text,
                }),
            )
            .await?;
        self.emit_tool_completions(id, completed).await;
        Ok(())
    }

    pub(crate) async fn finish_round(
        &self,
        id: &RoundId,
        outcome: &RoundOutcome,
        history: Vec<HistoryItem>,
        input_rejected: bool,
        summary: Option<SummaryCandidate>,
    ) -> Result<()> {
        let completed = self
            .write(
                id,
                Change::Finish {
                    status: outcome.into(),
                    history,
                    input_rejected,
                    summary,
                },
            )
            .await?;
        self.emit_tool_completions(id, completed).await;
        Ok(())
    }

    async fn emit_tool_completions(&self, id: &RoundId, completed: Vec<ToolCompletion>) {
        for call in completed {
            self.emit(Event::ToolFinished {
                id: id.clone(),
                step: call.step,
                call_id: call.call_id,
                outcome: call.outcome,
                text: call.text,
            })
            .await;
        }
    }

    fn cancel_active_after_failure(&self) {
        let id = self
            .active_round
            .lock()
            .expect("active round mutex poisoned")
            .as_ref()
            .map(|round| round.state.id.clone());
        if let Some(id) = id {
            self.request_cancel(&id);
        }
    }

    pub(crate) fn is_round_running(&self, id: &RoundId) -> bool {
        self.active_round
            .lock()
            .expect("active round mutex poisoned")
            .as_ref()
            .is_some_and(|round| &round.state.id == id && round.state.phase == Phase::Running)
    }

    pub(crate) async fn emit(&self, event: Event) {
        let _ = self.tx_event.send(event).await;
    }
}

#[cfg(test)]
mod round_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod resume_tests;

#[cfg(test)]
mod compact_tests;

#[cfg(test)]
mod batch_tests;
