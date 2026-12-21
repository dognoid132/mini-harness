use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex, Weak},
};

use super::{
    Change, FinalStatus, RoundRequest, SessionId, StoreBackend, StoreWriter, StoredSession,
    StoredUpdate, ToolCompletion, validate_summary,
};
use crate::{
    HarnessError, Result, RoundId, SessionSettings, ToolCallOutcome,
    context_manager::{
        HistoryItem, HistoryUpdate, RestoredHistory, RoundInterruption, SavedRoundStatus, Summary,
    },
    model::ToolBatch,
};

#[derive(Default)]
pub(super) struct MemoryStore {
    database: Arc<Mutex<Database>>,
}

#[derive(Default)]
struct Database {
    sessions: BTreeMap<uuid::Uuid, MemorySession>,
    sequence: i64,
    fail_next_finish: bool,
}

struct MemorySession {
    settings: SessionSettings,
    summary: Option<Summary>,
    rounds: Vec<MemoryRound>,
    revision: u64,
    lease: Weak<()>,
}

struct MemoryWriter {
    database: Arc<Mutex<Database>>,
    id: SessionId,
    revision: u64,
    _lease: Arc<()>,
}

impl MemoryStore {
    pub(super) fn fail_next_finish(&self) {
        self.database.lock().unwrap().fail_next_finish = true;
    }

    fn open(&self, id: SessionId, session: &mut MemorySession) -> Result<StoredSession> {
        if session.lease.strong_count() != 0 {
            return Err(HarnessError::SessionInUse(id));
        }
        session.settings.validate()?;
        let mut history = RestoredHistory::default();
        for round in &session.rounds {
            if matches!(round.request, RoundRequest::Input(_)) {
                history.append_dialogue(
                    round.id.clone(),
                    round.sequence,
                    round.input_rejected,
                    round.status.saved(),
                    round.items.clone(),
                )?;
            }
        }
        let lease = Arc::new(());
        session.lease = Arc::downgrade(&lease);
        Ok(StoredSession {
            settings: session.settings.clone(),
            history,
            summary: session.summary.clone(),
            writer: Box::new(MemoryWriter {
                database: Arc::clone(&self.database),
                id,
                revision: session.revision,
                _lease: lease,
            }),
        })
    }
}

impl StoreBackend for MemoryStore {
    fn create(&self, settings: SessionSettings) -> Result<StoredSession> {
        let id = SessionId::new();
        let mut session = MemorySession {
            settings,
            rounds: Vec::new(),
            summary: None,
            revision: 0,
            lease: Weak::new(),
        };
        let opened = self.open(id, &mut session)?;
        self.database.lock().unwrap().sessions.insert(id.0, session);
        Ok(opened)
    }

    fn load(&self, id: SessionId) -> Result<StoredSession> {
        let mut db = self.database.lock().unwrap();
        let session = db
            .sessions
            .get_mut(&id.0)
            .ok_or(HarnessError::SessionNotFound(id))?;
        self.open(id, session)
    }

    fn latest(&self, exclude: Option<SessionId>) -> Result<Option<SessionId>> {
        let db = self.database.lock().unwrap();
        Ok(db
            .sessions
            .keys()
            .rev()
            .copied()
            .map(SessionId)
            .find(|id| Some(*id) != exclude))
    }

    fn delete(&self, id: SessionId) -> Result<()> {
        let mut db = self.database.lock().unwrap();
        let session = db
            .sessions
            .get(&id.0)
            .ok_or(HarnessError::SessionNotFound(id))?;
        if session.lease.strong_count() != 0 {
            return Err(HarnessError::SessionInUse(id));
        }
        db.sessions.remove(&id.0);
        Ok(())
    }
}

impl MemoryWriter {
    fn session<'a>(&self, db: &'a mut Database) -> Result<&'a mut MemorySession> {
        db.sessions
            .get_mut(&self.id.0)
            .filter(|session| session.revision == self.revision)
            .ok_or(HarnessError::SessionWriteConflict)
    }
}

impl StoreWriter for MemoryWriter {
    fn id(&self) -> SessionId {
        self.id
    }

    fn save_settings(&mut self, settings: &SessionSettings) -> Result<()> {
        let mut db = self.database.lock().unwrap();
        let session = self.session(&mut db)?;
        session.settings = settings.clone();
        session.revision += 1;
        self.revision = session.revision;
        Ok(())
    }

    fn apply(&mut self, id: &RoundId, change: Change) -> Result<StoredUpdate> {
        let mut db = self.database.lock().unwrap();
        let mut update = StoredUpdate {
            history: HistoryUpdate::default(),
            tool_completions: Vec::new(),
        };
        if let Change::Queue(request) = change {
            if db
                .sessions
                .values()
                .any(|session| session.rounds.iter().any(|round| round.id == *id))
            {
                return Err(HarnessError::SessionStorage(
                    std::io::Error::other("duplicate round ID").into(),
                ));
            }
            let sequence = db.sequence + 1;
            let session = self.session(&mut db)?;
            session.rounds.push(MemoryRound {
                id: id.clone(),
                sequence,
                request,
                status: Status::Queued,
                input_rejected: false,
                items: Vec::new(),
                calls: Vec::new(),
            });
            db.sequence = sequence;
        } else {
            let fail =
                matches!(change, Change::Finish { .. }) && std::mem::take(&mut db.fail_next_finish);
            let session = self.session(&mut db)?;
            let index = session
                .rounds
                .iter()
                .position(|round| round.id == *id)
                .ok_or(HarnessError::InvalidSessionRecord("unknown round"))?;
            let mut candidate = session.rounds[index].clone();
            candidate.apply(change, session, &mut update)?;
            if fail {
                return Err(HarnessError::SessionStorage(
                    std::io::Error::other("injected commit failure").into(),
                ));
            }
            if let Some(summary) = &update.history.summary {
                session.summary = Some(summary.clone());
            }
            session.rounds[index] = candidate;
        }
        let session = self.session(&mut db)?;
        session.revision += 1;
        self.revision = session.revision;
        Ok(update)
    }
}

#[derive(Clone)]
enum Status {
    Queued,
    Running,
    Finished(FinalStatus),
}

impl Status {
    fn saved(&self) -> SavedRoundStatus {
        match self {
            Self::Queued => SavedRoundStatus::Queued,
            Self::Running => SavedRoundStatus::Running,
            Self::Finished(FinalStatus::Completed) => SavedRoundStatus::Completed,
            Self::Finished(FinalStatus::Cancelled) => SavedRoundStatus::Cancelled,
            Self::Finished(FinalStatus::Failed(_)) => SavedRoundStatus::Failed,
        }
    }
}

#[derive(Clone)]
struct MemoryRound {
    id: RoundId,
    sequence: i64,
    request: RoundRequest,
    status: Status,
    input_rejected: bool,
    items: Vec<HistoryItem>,
    calls: Vec<Invocation>,
}

#[derive(Clone)]
struct Invocation {
    step: usize,
    id: String,
    batch_start: usize,
    started: bool,
    outcome: Option<ToolCallOutcome>,
}

impl MemoryRound {
    fn apply(
        &mut self,
        change: Change,
        session: &MemorySession,
        update: &mut StoredUpdate,
    ) -> Result<()> {
        let history = &mut update.history;
        if let Change::Start(request) = change {
            if !matches!(self.status, Status::Queued) {
                return Err(HarnessError::InvalidSessionRecord(
                    "invalid round transition",
                ));
            }
            self.status = Status::Running;
            if let RoundRequest::Input(text) = request {
                let item = HistoryItem::User(text);
                self.items.push(item.clone());
                history.items.push(item);
                history.sequence = Some(self.sequence);
            }
            return Ok(());
        }
        if !matches!(self.status, Status::Running) {
            return Err(HarnessError::InvalidSessionRecord("round is not running"));
        }

        match change {
            Change::Queue(_) | Change::Start(_) => unreachable!(),
            Change::ToolBatch { step, batch } => self.register(step, batch)?,
            Change::ToolStarted { step, call_id } => {
                let call = self
                    .calls
                    .iter_mut()
                    .find(|call| call.outcome.is_none())
                    .filter(|call| call.step == step && call.id == call_id && !call.started)
                    .ok_or(HarnessError::InvalidSessionRecord(
                        "tool call is not next in the batch",
                    ))?;
                call.started = true;
            }
            Change::ToolResult(result) => {
                let started = result.outcome != ToolCallOutcome::Rejected;
                self.complete(result, started, update)?;
            }
            Change::Finish {
                status,
                history: items,
                input_rejected,
                summary,
            } => {
                let completed = matches!(status, FinalStatus::Completed);
                let cancelled = matches!(status, FinalStatus::Cancelled);
                while let Some(call) = self.outstanding() {
                    if completed {
                        return Err(HarnessError::InvalidSessionRecord(
                            "completed round has outstanding tool calls",
                        ));
                    }
                    let result = ToolCompletion::interrupted(
                        call.step,
                        call.id.clone(),
                        call.started,
                        cancelled,
                    );
                    self.complete(result, call.started, update)?;
                }
                if let Some(candidate) = summary {
                    if !completed {
                        return Err(HarnessError::StaleSummary);
                    }
                    let latest = session
                        .rounds
                        .iter()
                        .rev()
                        .find(|round| !round.items.is_empty())
                        .map(|round| round.sequence);
                    let covered = session.rounds.iter().any(|round| {
                        round.sequence == candidate.summary.through_round
                            && !round.input_rejected
                            && !round.items.is_empty()
                    });
                    validate_summary(
                        &candidate,
                        &self.request,
                        latest,
                        session
                            .summary
                            .as_ref()
                            .map(|summary| summary.through_round),
                        covered,
                    )?;
                    update.history.summary = Some(candidate.summary);
                }
                let mut items = items;
                if cancelled && matches!(self.request, RoundRequest::Input(_)) {
                    items.push(HistoryItem::RoundInterrupted(RoundInterruption::Cancelled));
                }
                self.items.extend_from_slice(&items);
                update.history.items.extend(items);
                self.status = Status::Finished(status);
                self.input_rejected = input_rejected;
                update.history.sequence = Some(self.sequence);
                update.history.completed = completed;
                update.history.input_rejected = input_rejected;
            }
        }
        Ok(())
    }

    fn outstanding(&self) -> Option<&Invocation> {
        self.calls.iter().find(|call| call.outcome.is_none())
    }

    fn register(&mut self, step: usize, batch: ToolBatch) -> Result<()> {
        if self.outstanding().is_some() {
            return Err(HarnessError::InvalidSessionRecord(
                "previous tool batch has outstanding calls",
            ));
        }
        if i64::try_from(step).is_err() {
            return Err(HarnessError::InvalidSessionRecord(
                "tool index is out of range",
            ));
        }
        let mut ids = HashSet::new();
        if step == 0
            || self.calls.iter().any(|old| old.step == step)
            || batch.calls.iter().any(|call| !ids.insert(&call.id))
        {
            return Err(HarnessError::SessionStorage(
                std::io::Error::other("invalid tool batch").into(),
            ));
        }
        for call in &batch.calls {
            self.calls.push(Invocation {
                step,
                id: call.id.clone(),
                batch_start: self.items.len(),
                started: false,
                outcome: None,
            });
        }
        self.items.push(HistoryItem::ToolCallBatch(batch));
        Ok(())
    }

    fn complete(
        &mut self,
        result: ToolCompletion,
        started: bool,
        update: &mut StoredUpdate,
    ) -> Result<()> {
        let call = self
            .calls
            .iter_mut()
            .find(|call| call.outcome.is_none())
            .filter(|call| {
                call.step == result.step && call.id == result.call_id && call.started == started
            })
            .ok_or(HarnessError::InvalidSessionRecord(
                "tool result does not match the pending invocation",
            ))?;
        let start = call.batch_start;
        call.outcome = Some(result.outcome);
        self.items.push(HistoryItem::ToolResult {
            call_id: result.call_id.clone(),
            text: result.text.clone(),
            is_error: result.outcome != ToolCallOutcome::Succeeded,
        });
        update.tool_completions.push(result);
        if self.outstanding().is_none() {
            update.history.sequence = Some(self.sequence);
            update.history.items.extend_from_slice(&self.items[start..]);
        }
        Ok(())
    }
}
