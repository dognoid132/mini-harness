mod regular;

use std::{future::Future, sync::Arc};
use tokio::task::JoinHandle;

use crate::session::Session;

pub(crate) enum TaskType {
    Regular,
    Compact,
}

#[derive(Debug)]
pub(crate) enum TaskError {
    Busy,
}

pub(crate) trait SessionTask: Send + Sync + 'static {
    fn kind(&self) -> TaskType;

    fn run(self, userinput: String) -> impl Future<Output = Result<(), TaskError>> + Send;

    fn abort(&self) {}
}

struct TaskRegistration(Arc<Session>);

impl Drop for TaskRegistration {
    fn drop(&mut self) {
        self.0
            .session_state
            .lock()
            .expect("session state mutex poisoned")
            .task_running = false;
    }
}

impl Session {
    pub(crate) async fn spawn_task(
        self: &Arc<Self>,
        userinput: String,
        task: impl SessionTask,
    ) -> Result<JoinHandle<Result<(), TaskError>>, TaskError> {
        let registration = {
            let mut state = self
                .session_state
                .lock()
                .expect("session state mutex poisoned");

            if state.task_running {
                return Err(TaskError::Busy);
            }

            state.task_running = true;
            TaskRegistration(Arc::clone(self))
        };

        let handle = tokio::spawn(async move {
            let _registration = registration;
            task.run(userinput).await
        });

        Ok(handle)
    }
}
