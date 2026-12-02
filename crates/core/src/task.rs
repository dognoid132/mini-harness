mod compact;
mod regular;

pub(crate) use compact::CompactTask;
pub(crate) use regular::RegularTask;

use std::{future::Future, sync::Arc};
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    HarnessError, Result,
    round::{Phase, RoundId, RoundOutcome, RoundState, RunningRound},
    session::Session,
};

pub(crate) trait SessionTask: Send + Sync + 'static {
    fn run(self) -> impl Future<Output = Result<String>> + Send;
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
        let execution = tokio::spawn(async move {
            started.await.map_err(|source| HarnessError::SignalLost {
                operation: "the round was started",
                source,
            })?;
            tokio::select! {
                result = task.run() => result.map(RoundOutcome::Completed),
                _ = execution_cancel.cancelled() => Ok(RoundOutcome::Cancelled),
            }
        });

        let session = Arc::clone(self);
        let supervised_id = id.clone();
        let supervisor = tokio::spawn(async move {
            let outcome = match execution.await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(err)) => RoundOutcome::Failed(err),
                Err(err) => RoundOutcome::Failed(err.into()),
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
                if cancelling {
                    RoundOutcome::Cancelled
                } else {
                    outcome
                }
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
