mod compact;
mod regular;

pub(crate) use compact::CompactTask;
pub(crate) use regular::RegularTask;

use std::{future::Future, sync::Arc};
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    HarnessError, Result,
    context_manager::{HistoryItem, SummaryCandidate},
    round::{Phase, RoundId, RoundOutcome, RoundState, RunningRound},
    session::Session,
    tools::ToolScope,
};

pub(crate) trait SessionTask: Send + Sync + 'static {
    /// Returns no output when the round was cancelled.
    fn run(self, context: TaskContext) -> impl Future<Output = Result<Option<TaskOutput>>> + Send;
}

pub(crate) struct TaskContext {
    pub(crate) session: Arc<Session>,
    pub(crate) round_id: RoundId,
    pub(crate) cancellation: CancellationToken,
    pub(crate) tool_scope: ToolScope,
}

pub(crate) struct TaskOutput {
    pub(crate) reply: String,
    pub(crate) history: Vec<HistoryItem>,
    pub(crate) summary: Option<SummaryCandidate>,
}

pub(crate) struct RunningTask {
    cancel: CancellationToken,
    supervisor: Option<JoinHandle<()>>,
}

pub(crate) struct TaskFinished {
    pub(crate) id: RoundId,
    pub(crate) outcome: RoundOutcome,
}

impl Session {
    pub(crate) fn spawn_task(
        self: &Arc<Self>,
        id: RoundId,
        task: impl SessionTask,
    ) -> oneshot::Receiver<RoundOutcome> {
        let (tx_finished, rx_finished) = oneshot::channel();
        let mut active = self
            .active_round
            .lock()
            .expect("active round mutex poisoned");
        assert!(active.is_none(), "a round is already running");
        let (start, started) = oneshot::channel();
        let cancel = CancellationToken::new();
        let execution_cancel = cancel.clone();
        let tool_scope = ToolScope::default();
        let context = TaskContext {
            session: Arc::clone(self),
            round_id: id.clone(),
            cancellation: cancel.clone(),
            tool_scope: tool_scope.clone(),
        };
        let mut execution = tokio::spawn(async move {
            started.await.map_err(|source| HarnessError::SignalLost {
                operation: "the round was started",
                source,
            })?;
            task.run(context).await
        });

        let session = Arc::clone(self);
        let supervised_id = id.clone();
        let supervisor = tokio::spawn(async move {
            let limits = &session.settings().execution;
            let joined = tokio::select! {
                biased;
                result = &mut execution => result,
                _ = execution_cancel.cancelled() => {
                    match tokio::time::timeout(limits.cancel_grace, &mut execution).await {
                        Ok(result) => result,
                        Err(_) => {
                            execution.abort();
                            execution.await
                        }
                    }
                }
            };
            let (mut outcome, history, summary) = match joined {
                Ok(Ok(Some(output))) => (
                    RoundOutcome::Completed(output.reply),
                    output.history,
                    output.summary,
                ),
                Ok(Ok(None)) => (RoundOutcome::Cancelled, Vec::new(), None),
                Ok(Err(err)) => (RoundOutcome::Failed(err), Vec::new(), None),
                Err(err) => (RoundOutcome::Failed(err.into()), Vec::new(), None),
            };
            let input_rejected = matches!(
                outcome,
                RoundOutcome::Failed(HarnessError::ContextBudgetExceeded {
                    before_first_sample: true,
                    ..
                })
            );
            let cleanup_failed = match tool_scope.clean_up(limits.cleanup_timeout).await {
                Ok(()) => false,
                Err(error) => {
                    session.block_after_cleanup_failure();
                    outcome = RoundOutcome::Failed(error);
                    true
                }
            };
            let outcome = {
                let mut active = session
                    .active_round
                    .lock()
                    .expect("active round mutex poisoned");
                let Some(round) = active.as_mut().filter(|r| r.state.id == supervised_id) else {
                    return;
                };
                let cancelling = round.state.phase == Phase::Cancelling;
                round.state.phase = Phase::Finishing;
                if cancelling && !cleanup_failed {
                    RoundOutcome::Cancelled
                } else {
                    outcome
                }
            };
            let (history, summary) = if matches!(outcome, RoundOutcome::Completed(_)) {
                (history, summary)
            } else {
                (Vec::new(), None)
            };
            let outcome = match session
                .finish_round(&supervised_id, &outcome, history, input_rejected, summary)
                .await
            {
                Ok(()) => outcome,
                Err(HarnessError::SessionStoreClosed)
                    if matches!(outcome, RoundOutcome::Failed(_)) =>
                {
                    outcome
                }
                Err(error) => RoundOutcome::Failed(error),
            };
            let _ = tx_finished.send(outcome);
        });
        *active = Some(RunningRound {
            task: RunningTask {
                cancel,
                supervisor: Some(supervisor),
            },
            state: RoundState {
                id,
                phase: Phase::Running,
            },
        });
        drop(active);
        let _ = start.send(());
        rx_finished
    }

    pub(crate) fn request_cancel(&self, id: &RoundId) -> bool {
        let mut active = self
            .active_round
            .lock()
            .expect("active round mutex poisoned");
        let Some(round) = active.as_mut() else {
            return false;
        };
        if &round.state.id != id || round.state.phase != Phase::Running {
            return false;
        }
        round.state.phase = Phase::Cancelling;
        round.task.cancel.cancel();
        true
    }

    pub(crate) async fn on_task_finished(&self, finished: TaskFinished) -> Option<RoundOutcome> {
        let supervisor = {
            let mut active = self
                .active_round
                .lock()
                .expect("active round mutex poisoned");
            let round = active.as_mut().filter(|r| r.state.id == finished.id)?;
            round.task.supervisor.take()?
        };
        let result = supervisor.await;
        // Release the slot after the supervisor exits so the next round waits for cleanup.
        *self
            .active_round
            .lock()
            .expect("active round mutex poisoned") = None;
        Some(match result {
            Ok(()) => finished.outcome,
            Err(err) => RoundOutcome::Failed(err.into()),
        })
    }
}
