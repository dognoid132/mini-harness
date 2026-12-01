mod regular;

pub(crate) use regular::RegularTask;

use std::{future::Future, io};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use crate::{round::RunningRound, session::Session};

pub(crate) enum TaskType {
    Regular,
    Compact,
}

pub(crate) trait SessionTask: Send + Sync + 'static {
    fn kind(&self) -> TaskType;

    fn run(self, input: String) -> impl Future<Output = io::Result<()>> + Send;

    fn abort(&self) {}
}

pub(crate) struct RunningTask {
    supervisor: Option<JoinHandle<()>>,
}

pub(crate) struct TaskFinished {
    pub(crate) result: Result<(), String>,
}

impl Session {
    pub(crate) fn spawn_task(
        &self,
        input: String,
        task: impl SessionTask,
        tx_finished: mpsc::Sender<TaskFinished>,
    ) {
        let mut active = self
            .active_round
            .lock()
            .expect("active round mutex poisoned");
        assert!(active.is_none(), "a round is already running");

        // Let execution read the registered round even on a multithreaded runtime.
        let (start, started) = oneshot::channel();
        let execution = tokio::spawn(async move {
            started.await.map_err(io::Error::other)?;
            task.run(input).await
        });
        let supervisor = tokio::spawn(async move {
            let result = match execution.await {
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = tx_finished.send(TaskFinished { result }).await;
        });
        *active = Some(RunningRound {
            task: RunningTask {
                supervisor: Some(supervisor),
            },
        });
        drop(active);
        let _ = start.send(());
    }

    pub(crate) async fn on_task_finished(&self, finished: TaskFinished) -> Result<(), String> {
        // Move the handle out so the round stays occupied while we wait outside the lock.
        let supervisor = self
            .active_round
            .lock()
            .expect("active round mutex poisoned")
            .as_mut()
            .expect("task completion requires an active round")
            .task
            .supervisor
            .take()
            .expect("task completion is handled once");
        let supervisor_result = supervisor.await;
        *self
            .active_round
            .lock()
            .expect("active round mutex poisoned") = None;

        supervisor_result.map_err(|error| error.to_string())?;
        finished.result
    }
}
