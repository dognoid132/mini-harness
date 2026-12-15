use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

mod tool_batch;

use super::SessionId;
use crate::{
    HarnessError, Result, SessionSettings, ToolCallOutcome,
    context_manager::{
        HistoryItem, HistoryUpdate, RestoredHistory, RoundInterruption, SavedRoundStatus, Summary,
        SummaryCandidate,
    },
    model::ToolBatch,
    round::{RoundId, RoundOutcome},
};

const SCHEMA_VERSION: i64 = 4;
const DATABASE_NAME: &str = "sessions.sqlite3";

#[derive(Clone)]
pub struct SessionStore {
    directory: PathBuf,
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

pub(super) struct StoredUpdate {
    pub(super) history: HistoryUpdate,
    pub(super) tool_completions: Vec<ToolCompletion>,
}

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
    pub(super) writer: StoreWriter,
}

pub(super) struct StoreWriter {
    connection: Connection,
    id: SessionId,
    revision: i64,
    _session_lock: Option<File>,
}

impl SessionStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    pub async fn latest(&self, exclude: Option<SessionId>) -> Result<Option<SessionId>> {
        let path = self.directory.join(DATABASE_NAME);
        tokio::task::spawn_blocking(move || {
            if !path.try_exists()? {
                return Ok(None);
            }
            let connection = open_database(&path)?;
            let id: Option<String> = connection.query_row(
                "SELECT id FROM sessions WHERE (?1 IS NULL OR id != ?1) ORDER BY id DESC LIMIT 1",
                [exclude.map(|id| id.to_string())],
                |row| row.get(0),
            ).optional()?;
            id.map(|id| {
                id.parse()
                    .map_err(|_| HarnessError::InvalidSessionRecord("invalid session ID"))
            })
            .transpose()
        })
        .await?
    }

    pub async fn delete(&self, id: SessionId) -> Result<()> {
        let path = self.directory.join(DATABASE_NAME);
        let directory = self.directory.clone();
        let legacy_path = self.legacy_path(id);
        tokio::task::spawn_blocking(move || {
            if !path.try_exists()? && !legacy_path.try_exists()? {
                return Err(HarnessError::SessionNotFound(id));
            }
            let _lock = lock_session(&directory, id)?;
            if path.try_exists()?
                && open_database(&path)?
                    .execute("DELETE FROM sessions WHERE id = ?1", [id.to_string()])?
                    == 1
            {
                return Ok(());
            }
            if legacy_path.try_exists()? {
                fs::remove_file(legacy_path)?;
                return Ok(());
            }
            Err(HarnessError::SessionNotFound(id))
        })
        .await?
    }

    pub(super) async fn create(&self, settings: SessionSettings) -> Result<StoredSession> {
        let directory = self.directory.clone();
        tokio::task::spawn_blocking(move || {
            fs::create_dir_all(&directory)?;
            let id = SessionId::new();
            let lock = lock_session(&directory, id)?;
            let mut stored =
                create_session(open_database(&directory.join(DATABASE_NAME))?, id, settings)?;
            stored.writer._session_lock = Some(lock);
            Ok(stored)
        })
        .await?
    }

    pub(super) async fn load(&self, id: SessionId) -> Result<StoredSession> {
        let path = self.directory.join(DATABASE_NAME);
        let directory = self.directory.clone();
        let legacy_path = self.legacy_path(id);
        tokio::task::spawn_blocking(move || {
            if path.try_exists()? {
                let lock = lock_session(&directory, id)?;
                match load_session(open_database(&path)?, id) {
                    Ok(mut stored) => {
                        validate_workspace(&stored.settings.workspace)?;
                        stored.writer._session_lock = Some(lock);
                        return Ok(stored);
                    }
                    Err(HarnessError::SessionNotFound(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            if legacy_path.try_exists()? {
                return Err(HarnessError::LegacySession(id));
            }
            Err(HarnessError::SessionNotFound(id))
        })
        .await?
    }

    fn legacy_path(&self, id: SessionId) -> PathBuf {
        self.directory.join(format!("{id}.session"))
    }
}

fn lock_session(directory: &Path, id: SessionId) -> Result<File> {
    let lock_directory = directory.join("locks");
    fs::create_dir_all(&lock_directory)?;
    // Keep the path stable so all processes lock the same file.
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_directory.join(id.to_string()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(HarnessError::SessionInUse(id)),
        Err(TryLockError::Error(error)) => Err(error.into()),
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

pub(super) fn create_session(
    connection: Connection,
    id: SessionId,
    settings: SessionSettings,
) -> Result<StoredSession> {
    settings.validate()?;
    connection.execute(
        "INSERT INTO sessions (id, settings) VALUES (?1, ?2)",
        params![id.to_string(), serde_json::to_string(&settings)?],
    )?;
    Ok(StoredSession {
        settings,
        history: RestoredHistory::default(),
        summary: None,
        writer: StoreWriter {
            connection,
            id,
            revision: 0,
            _session_lock: None,
        },
    })
}

fn load_session(mut connection: Connection, id: SessionId) -> Result<StoredSession> {
    let tx = connection.transaction()?;
    let session_id = id.to_string();
    let (settings, revision): (String, i64) = tx
        .query_row(
            "SELECT settings, revision FROM sessions WHERE id = ?1",
            [&session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(HarnessError::SessionNotFound(id))?;
    let history = restore_history(&tx, &session_id)?;
    let summary = read_summary(&tx, &session_id)?;
    if let Some(summary) = &summary
        && (!history
            .dialogues
            .iter()
            .any(|round| round.sequence == summary.through_round && !round.input_rejected)
            || summary.text.trim().is_empty())
    {
        return Err(HarnessError::InvalidSessionRecord(
            "summary coverage is invalid",
        ));
    }
    tx.commit()?;
    let settings: SessionSettings = serde_json::from_str(&settings)?;
    settings.validate()?;
    Ok(StoredSession {
        settings,
        history,
        summary,
        writer: StoreWriter {
            connection,
            id,
            revision,
            _session_lock: None,
        },
    })
}

fn restore_history(tx: &Transaction<'_>, session_id: &str) -> Result<RestoredHistory> {
    let mut items_by_round = HashMap::<String, Vec<HistoryItem>>::new();
    let mut messages = tx
        .prepare("SELECT round_id, payload FROM history WHERE session_id = ?1 ORDER BY sequence")?;
    let mut rows = messages.query([session_id])?;
    while let Some(row) = rows.next()? {
        let round_id = row.get(0)?;
        let payload: String = row.get(1)?;
        items_by_round
            .entry(round_id)
            .or_default()
            .push(serde_json::from_str(&payload)?);
    }

    let mut history = RestoredHistory::default();
    let mut rounds = tx.prepare(
        "SELECT id, request, status, sequence, input_rejected FROM rounds WHERE session_id = ?1 ORDER BY sequence",
    )?;
    let mut rows = rounds.query([session_id])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let request: String = row.get(1)?;
        let status: String = row.get(2)?;
        let items = items_by_round.remove(&id).unwrap_or_default();
        if matches!(
            serde_json::from_str::<RoundRequest>(&request)?,
            RoundRequest::Input(_)
        ) {
            history.append_dialogue(
                id.parse()
                    .map_err(|_| HarnessError::InvalidSessionRecord("invalid round ID"))?,
                row.get(3)?,
                row.get(4)?,
                SavedRoundStatus::try_from(status.as_str())?,
                items,
            )?;
        }
    }
    if !items_by_round.is_empty() {
        return Err(HarnessError::InvalidSessionRecord(
            "history references an unknown round",
        ));
    }
    Ok(history)
}

fn open_database(path: &Path) -> Result<Connection> {
    let mut connection = Connection::open(path)?;
    initialize_schema(&mut connection)?;
    Ok(connection)
}

pub(super) fn initialize_schema(connection: &mut Connection) -> Result<()> {
    connection.busy_timeout(Duration::from_secs(2))?;
    connection.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(HarnessError::SessionSchema(version));
    }
    if version == 0 {
        tx.execute_batch(include_str!("store/schema.sql"))?;
    }
    if version < 2 {
        tx.execute_batch(include_str!("store/migration_v2.sql"))?;
    }
    if version < 3 {
        tx.execute_batch(include_str!("store/migration_v3.sql"))?;
    }
    if version < 4 {
        tx.execute_batch(include_str!("store/migration_v4.sql"))?;
    }
    tx.commit()?;
    Ok(())
}

impl StoreWriter {
    pub(super) fn id(&self) -> SessionId {
        self.id
    }

    pub(super) fn save_settings(&mut self, settings: &SessionSettings) -> Result<()> {
        let updated = self.connection.execute(
            "UPDATE sessions SET settings = ?1, revision = revision + 1
             WHERE id = ?2 AND revision = ?3",
            params![
                serde_json::to_string(settings)?,
                self.id.to_string(),
                self.revision
            ],
        )?;
        if updated != 1 {
            return Err(HarnessError::SessionWriteConflict);
        }
        self.revision += 1;
        Ok(())
    }

    pub(super) fn apply(&mut self, round: &RoundId, change: Change) -> Result<StoredUpdate> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session_id = self.id.to_string();
        let round_id = round.to_string();
        let updated = tx.execute(
            "UPDATE sessions SET revision = revision + 1 WHERE id = ?1 AND revision = ?2",
            params![session_id, self.revision],
        )?;
        if updated != 1 {
            return Err(HarnessError::SessionWriteConflict);
        }

        let mut update = HistoryUpdate::default();
        let mut tool_completions = Vec::new();
        update.items = match change {
            Change::Queue(request) => {
                tx.execute(
                    "INSERT INTO rounds (id, session_id, request, status) VALUES (?1, ?2, ?3, 'queued')",
                    params![round_id, session_id, serde_json::to_string(&request)?],
                )?;
                Vec::new()
            }
            Change::Start(request) => {
                set_status(&tx, &session_id, &round_id, "queued", "running", None)?;
                match request {
                    RoundRequest::Input(prompt) => {
                        let user = HistoryItem::User(prompt);
                        append(&tx, &session_id, &round_id, &user)?;
                        vec![user]
                    }
                    RoundRequest::Compact => Vec::new(),
                }
            }
            Change::ToolBatch { step, batch } => {
                ensure_running(&tx, &session_id, &round_id)?;
                if tool_batch::has_outstanding(&tx, &round_id)? {
                    return Err(HarnessError::InvalidSessionRecord(
                        "previous tool batch has outstanding calls",
                    ));
                }
                tool_batch::register(&tx, &session_id, &round_id, step, batch)?;
                Vec::new()
            }
            Change::ToolStarted { step, call_id } => {
                ensure_running(&tx, &session_id, &round_id)?;
                tool_batch::start(&tx, &round_id, step, &call_id)?;
                Vec::new()
            }
            Change::ToolResult(completion) => {
                ensure_running(&tx, &session_id, &round_id)?;
                let previous_status = if completion.outcome == ToolCallOutcome::Rejected {
                    "pending"
                } else {
                    "running"
                };
                let items = tool_batch::record_result(
                    &tx,
                    &session_id,
                    &round_id,
                    &completion,
                    previous_status,
                )?;
                tool_completions.push(completion);
                items
            }
            Change::Finish {
                status,
                history,
                input_rejected,
                summary,
            } => {
                let (status, error) = match &status {
                    FinalStatus::Completed => ("completed", None),
                    FinalStatus::Cancelled => ("cancelled", None),
                    FinalStatus::Failed(error) => ("failed", Some(error.as_str())),
                };
                update.completed = status == "completed";
                update.input_rejected = input_rejected;
                update.sequence = round_sequence(&tx, &session_id, &round_id)?;
                if update.completed && tool_batch::has_outstanding(&tx, &round_id)? {
                    return Err(HarnessError::InvalidSessionRecord(
                        "completed round has outstanding tool calls",
                    ));
                }
                let (mut visible, completions) = tool_batch::finish_remaining(
                    &tx,
                    &session_id,
                    &round_id,
                    status == "cancelled",
                )?;
                tool_completions = completions;
                set_status(&tx, &session_id, &round_id, "running", status, error)?;
                if input_rejected {
                    tx.execute(
                        "UPDATE rounds SET input_rejected = 1 WHERE session_id = ?1 AND id = ?2",
                        params![session_id, round_id],
                    )?;
                }
                if let Some(candidate) = summary {
                    if !update.completed {
                        return Err(HarnessError::StaleSummary);
                    }
                    update.summary = Some(save_summary(&tx, &session_id, &round_id, candidate)?);
                }
                for item in &history {
                    append(&tx, &session_id, &round_id, item)?;
                }
                visible.extend(history);
                if status == "cancelled" {
                    let request: String = tx.query_row(
                        "SELECT request FROM rounds WHERE session_id = ?1 AND id = ?2",
                        params![session_id, round_id],
                        |row| row.get(0),
                    )?;
                    if matches!(
                        serde_json::from_str::<RoundRequest>(&request)?,
                        RoundRequest::Input(_)
                    ) {
                        let marker = HistoryItem::RoundInterrupted(RoundInterruption::Cancelled);
                        append(&tx, &session_id, &round_id, &marker)?;
                        visible.push(marker);
                    }
                }
                visible
            }
        };
        if update.sequence.is_none() && !update.items.is_empty() {
            update.sequence = round_sequence(&tx, &session_id, &round_id)?;
        }
        tx.commit()?;
        self.revision += 1;
        Ok(StoredUpdate {
            history: update,
            tool_completions,
        })
    }
}

fn round_sequence(tx: &Transaction<'_>, session: &str, round: &str) -> Result<Option<i64>> {
    Ok(tx
        .query_row(
            "SELECT sequence FROM rounds WHERE session_id = ?1 AND id = ?2",
            params![session, round],
            |row| row.get(0),
        )
        .optional()?)
}

fn read_summary(tx: &Transaction<'_>, session: &str) -> Result<Option<Summary>> {
    Ok(tx
        .query_row(
            "SELECT through_round, text FROM session_summaries WHERE session_id = ?1",
            [session],
            |row| {
                Ok(Summary {
                    through_round: row.get(0)?,
                    text: row.get(1)?,
                })
            },
        )
        .optional()?)
}

fn save_summary(
    tx: &Transaction<'_>,
    session: &str,
    round: &str,
    candidate: SummaryCandidate,
) -> Result<Summary> {
    let request: String = tx.query_row(
        "SELECT request FROM rounds WHERE session_id = ?1 AND id = ?2",
        params![session, round],
        |row| row.get(0),
    )?;
    let latest: Option<i64> = tx.query_row(
        "SELECT MAX(sequence) FROM rounds
         WHERE session_id = ?1 AND EXISTS (SELECT 1 FROM history WHERE round_id = rounds.id)",
        [session],
        |row| row.get(0),
    )?;
    let previous = read_summary(tx, session)?.map(|summary| summary.through_round);
    let Summary {
        through_round,
        text,
    } = &candidate.summary;
    let covered: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM rounds WHERE session_id = ?1 AND sequence = ?2
         AND input_rejected = 0 AND EXISTS (SELECT 1 FROM history WHERE round_id = rounds.id))",
        params![session, through_round],
        |row| row.get(0),
    )?;
    if !matches!(
        serde_json::from_str::<RoundRequest>(&request)?,
        RoundRequest::Compact
    ) || latest != Some(candidate.source_round)
        || previous != candidate.previous_through
        || previous.is_some_and(|previous| previous >= *through_round)
        || *through_round >= candidate.source_round
        || !covered
        || text.trim().is_empty()
    {
        return Err(HarnessError::StaleSummary);
    }
    tx.execute(
        "INSERT INTO session_summaries (session_id, through_round, text) VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id) DO UPDATE SET through_round = excluded.through_round, text = excluded.text",
        params![session, through_round, text],
    )?;
    Ok(candidate.summary)
}

fn set_status(
    tx: &Transaction<'_>,
    session: &str,
    round: &str,
    from: &str,
    to: &str,
    error: Option<&str>,
) -> Result<()> {
    let updated = tx.execute(
        "UPDATE rounds SET status = ?1, error = ?2 WHERE session_id = ?3 AND id = ?4 AND status = ?5",
        params![to, error, session, round, from],
    )?;
    if updated != 1 {
        return Err(HarnessError::InvalidSessionRecord(
            "invalid round transition",
        ));
    }
    Ok(())
}

fn ensure_running(tx: &Transaction<'_>, session: &str, round: &str) -> Result<()> {
    let running: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM rounds WHERE session_id = ?1 AND id = ?2 AND status = 'running')",
        params![session, round], |row| row.get(0),
    )?;
    if !running {
        return Err(HarnessError::InvalidSessionRecord(
            "tool record belongs to an inactive round",
        ));
    }
    Ok(())
}

fn append(tx: &Transaction<'_>, session: &str, round: &str, item: &HistoryItem) -> Result<i64> {
    tx.execute(
        "INSERT INTO history (session_id, round_id, payload) VALUES (?1, ?2, ?3)",
        params![session, round, serde_json::to_string(item)?],
    )?;
    Ok(tx.last_insert_rowid())
}

#[cfg(test)]
mod tests;
