use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{HarnessError, Result};

type Cleanup = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
type CleanupResult = std::result::Result<(), String>;

enum CleanupState {
    Open(Vec<Cleanup>),
    Draining(watch::Receiver<Option<CleanupResult>>),
}

pub struct ToolExecutionContext {
    cancellation: CancellationToken,
    cleanup: Mutex<CleanupState>,
}

impl ToolExecutionContext {
    fn new(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            cleanup: Mutex::new(CleanupState::Open(Vec::new())),
        }
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Register an owned cleanup before starting work that can outlive the tool future.
    pub fn register_cleanup(
        &self,
        cleanup: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<()> {
        let mut state = self.cleanup.lock().expect("tool cleanup mutex poisoned");
        match &mut *state {
            CleanupState::Open(cleanups) => {
                cleanups.push(Box::pin(cleanup));
                Ok(())
            }
            CleanupState::Draining(_) => Err(HarnessError::ToolCleanup(
                "tool is already closing".to_owned(),
            )),
        }
    }

    async fn clean_up(&self, timeout: Duration) -> Result<()> {
        self.cancellation.cancel();
        let mut completion = {
            let mut state = self.cleanup.lock().expect("tool cleanup mutex poisoned");
            match &mut *state {
                CleanupState::Draining(completion) => completion.clone(),
                CleanupState::Open(cleanups) => {
                    let cleanups = std::mem::take(cleanups);
                    let (done, completion) = watch::channel(None);
                    if cleanups.is_empty() {
                        let _ = done.send(Some(Ok(())));
                    } else {
                        // The supervisor can still wait for this worker if tool execution is aborted.
                        tokio::spawn(async move {
                            let _ = done.send(Some(run_cleanups(cleanups, timeout).await));
                        });
                    }
                    *state = CleanupState::Draining(completion.clone());
                    completion
                }
            }
        };
        let result = completion
            .wait_for(Option::is_some)
            .await
            .map_err(|_| HarnessError::ToolCleanup("cleanup worker stopped".to_owned()))?;
        result
            .as_ref()
            .expect("cleanup result is present")
            .clone()
            .map_err(HarnessError::ToolCleanup)
    }
}

async fn run_cleanups(cleanups: Vec<Cleanup>, timeout: Duration) -> CleanupResult {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut error = None;
    for cleanup in cleanups.into_iter().rev() {
        let mut task = tokio::spawn(cleanup);
        let failure = match tokio::time::timeout_at(deadline, &mut task).await {
            Ok(Ok(Ok(()))) => continue,
            Ok(Ok(Err(failure))) => failure.to_string(),
            Ok(Err(join)) => join.to_string(),
            Err(_) => {
                task.abort();
                let _ = task.await;
                return Err("cleanup deadline exceeded".to_owned());
            }
        };
        error.get_or_insert(failure);
    }
    error.map_or(Ok(()), Err)
}

#[derive(Clone, Default)]
pub(crate) struct ToolScope {
    active: Arc<Mutex<Option<Arc<ToolExecutionContext>>>>,
}

impl ToolScope {
    pub(crate) fn start(&self, cancellation: CancellationToken) -> Arc<ToolExecutionContext> {
        let execution = Arc::new(ToolExecutionContext::new(cancellation.child_token()));
        let mut active = self.active.lock().expect("tool scope mutex poisoned");
        assert!(active.is_none(), "previous tool has not finished");
        *active = Some(Arc::clone(&execution));
        execution
    }

    pub(crate) async fn clean_up(&self, timeout: Duration) -> Result<()> {
        let execution = self
            .active
            .lock()
            .expect("tool scope mutex poisoned")
            .clone();
        if let Some(execution) = execution {
            execution.clean_up(timeout).await?;
            self.active
                .lock()
                .expect("tool scope mutex poisoned")
                .take();
        }
        Ok(())
    }
}
