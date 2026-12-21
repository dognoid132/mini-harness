use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use super::SessionId;
use crate::{
    HarnessError, Result, SessionSettings, ToolCallOutcome,
    context_manager::{HistoryItem, HistoryUpdate, RestoredHistory, Summary, SummaryCandidate},
    model::ToolBatch,
    round::{RoundId, RoundOutcome},
};

#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod memory;
mod sqlite;

#[derive(Clone)]
pub struct SessionStore {
    backend: Arc<dyn StoreBackend>,
}

trait StoreBackend: Send + Sync {
    fn create(&self, settings: SessionSettings) -> Result<StoredSession>;
    fn load(&self, id: SessionId) -> Result<StoredSession>;
    fn latest(&self, exclude: Option<SessionId>) -> Result<Option<SessionId>>;
    fn delete(&self, id: SessionId) -> Result<()>;
}

pub(super) trait StoreWriter: Send {
    fn id(&self) -> SessionId;
    fn apply(&mut self, round: &RoundId, change: Change) -> Result<StoredUpdate>;
    fn save_settings(&mut self, settings: &SessionSettings) -> Result<()>;
}

impl SessionStore {
    pub fn new(directory: PathBuf) -> Self {
        Self::with_backend(sqlite::SqliteStore::new(directory))
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self::with_backend(memory::MemoryStore::default())
    }

    fn with_backend(backend: impl StoreBackend + 'static) -> Self {
        Self {
            backend: Arc::new(backend),
        }
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&dyn StoreBackend) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || operation(backend.as_ref())).await?
    }

    pub(super) async fn create(&self, settings: SessionSettings) -> Result<StoredSession> {
        self.run(move |backend| backend.create(settings)).await
    }

    pub(super) async fn load(&self, id: SessionId) -> Result<StoredSession> {
        self.run(move |backend| {
            let stored = backend.load(id)?;
            validate_workspace(&stored.settings.workspace)?;
            Ok(stored)
        })
        .await
    }

    pub async fn latest(&self, exclude: Option<SessionId>) -> Result<Option<SessionId>> {
        self.run(move |backend| backend.latest(exclude)).await
    }

    pub async fn delete(&self, id: SessionId) -> Result<()> {
        self.run(move |backend| backend.delete(id)).await
    }
}

fn validate_workspace(path: &Path) -> Result<()> {
    let metadata = fs::metadata(path).map_err(|source| HarnessError::SessionWorkspace {
        path: path.to_owned(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(HarnessError::SessionWorkspace {
            path: path.to_owned(),
            source: std::io::ErrorKind::NotADirectory.into(),
        });
    }
    Ok(())
}

fn validate_summary(
    candidate: &SummaryCandidate,
    request: &RoundRequest,
    latest: Option<i64>,
    previous: Option<i64>,
    covered: bool,
) -> Result<()> {
    let Summary {
        through_round,
        text,
    } = &candidate.summary;
    if !matches!(request, RoundRequest::Compact)
        || latest != Some(candidate.source_round)
        || previous != candidate.previous_through
        || previous.is_some_and(|previous| previous >= *through_round)
        || *through_round >= candidate.source_round
        || !covered
        || text.trim().is_empty()
    {
        return Err(HarnessError::StaleSummary);
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RoundRequest {
    Input(String),
    Compact,
}

pub(super) enum Change {
    Queue(RoundRequest),
    Start(RoundRequest),
    ToolBatch {
        step: usize,
        batch: ToolBatch,
    },
    ToolStarted {
        step: usize,
        call_id: String,
    },
    ToolResult(ToolCompletion),
    Finish {
        status: FinalStatus,
        history: Vec<HistoryItem>,
        input_rejected: bool,
        summary: Option<SummaryCandidate>,
    },
}

pub(super) struct ToolCompletion {
    pub(super) step: usize,
    pub(super) call_id: String,
    pub(super) outcome: ToolCallOutcome,
    pub(super) text: String,
}

impl ToolCompletion {
    fn interrupted(step: usize, call_id: String, running: bool, cancelled: bool) -> Self {
        let (outcome, text) = match (running, cancelled) {
            (false, _) => (
                ToolCallOutcome::NotStarted,
                "tool was not started before the round ended",
            ),
            (true, true) => (
                ToolCallOutcome::Cancelled,
                "tool execution ended before a result was saved (cancelled)",
            ),
            (true, false) => (
                ToolCallOutcome::Failed,
                "tool execution ended before a result was saved (failed)",
            ),
        };
        Self {
            step,
            call_id,
            outcome,
            text: text.to_owned(),
        }
    }
}

pub(super) struct StoredUpdate {
    pub(super) history: HistoryUpdate,
    pub(super) tool_completions: Vec<ToolCompletion>,
}

#[cfg_attr(test, derive(Clone))]
pub(super) enum FinalStatus {
    Completed,
    Cancelled,
    Failed(String),
}

impl From<&RoundOutcome> for FinalStatus {
    fn from(outcome: &RoundOutcome) -> Self {
        match outcome {
            RoundOutcome::Completed(_) => Self::Completed,
            RoundOutcome::Cancelled => Self::Cancelled,
            RoundOutcome::Failed(error) => Self::Failed(error.to_string()),
        }
    }
}

pub(super) struct StoredSession {
    pub(super) settings: SessionSettings,
    pub(super) history: RestoredHistory,
    pub(super) summary: Option<Summary>,
    pub(super) writer: Box<dyn StoreWriter>,
}

#[cfg(test)]
pub(super) mod tests;
