use std::{fs, sync::Arc, time::Duration};

use rusqlite::{Connection, params};
use tempfile::TempDir;

use super::sqlite::{
    DATABASE_NAME, SCHEMA_VERSION, create_session, initialize_schema, load_session, open_database,
};
use super::*;
use crate::{
    Event, HarnessError, SessionFailure, SessionHandle,
    context_manager::RoundInterruption,
    model::{ModelResponse, ScriptedModel, ToolCall},
};

pub(in crate::session) fn test_stored_session(settings: SessionSettings) -> StoredSession {
    let mut connection = Connection::open_in_memory().unwrap();
    initialize_schema(&mut connection).unwrap();
    create_session(connection, SessionId::new(), settings, None).unwrap()
}

fn fixture() -> (TempDir, SessionStore, SessionSettings) {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let mut settings = SessionSettings::new(directory.path().to_path_buf());
    settings.instructions = Some("Stay in the workspace.".to_owned());
    settings.max_steps = 3;
    (directory, store, settings)
}

fn tool_call() -> ToolCall {
    ToolCall {
        id: "echo-1".to_owned(),
        name: "echo".to_owned(),
        arguments: r#"{"text":"saved"}"#.to_owned(),
        assistant_text: None,
    }
}

#[tokio::test]
async fn pre_exec_sessions_keep_their_existing_tool_deadline_and_read_only_profile() {
    let (directory, store, mut settings) = fixture();
    settings.execution.tool_timeout = Duration::from_secs(13);
    let id = store.create(settings.clone()).await.unwrap().writer.id();
    let db = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    db.execute(
        "UPDATE sessions SET settings = json_remove(settings, '$.exec')",
        [],
    )
    .unwrap();
    let loaded = store.load(id).await.unwrap();
    assert_eq!(loaded.settings.exec.profile, crate::ExecProfile::ReadOnly);
    assert_eq!(loaded.settings.exec.command_timeout, None);
    assert_eq!(loaded.settings, settings);
}

#[test]
fn zero_command_timeout_is_invalid() {
    let (_, _, mut settings) = fixture();
    settings.exec.command_timeout = Some(Duration::ZERO);
    assert!(matches!(
        settings.validate(),
        Err(HarnessError::InvalidSessionSettings(
            "command timeout must be positive"
        ))
    ));
}

#[tokio::test]
async fn cloned_store_respects_writer_lock_and_latest_exclusion() {
    let (_directory, store, settings) = fixture();
    let other = store.clone();
    let first = store.create(settings.clone()).await.unwrap().writer.id();
    let active = store.create(settings).await.unwrap();
    let second = active.writer.id();
    assert_eq!(other.latest(Some(second)).await.unwrap(), Some(first));
    assert!(
        matches!(other.delete(second).await, Err(HarnessError::SessionInUse(id)) if id == second)
    );

    drop(active);
    let reopened = other.load(second).await.unwrap();
    assert!(
        matches!(store.delete(second).await, Err(HarnessError::SessionInUse(id)) if id == second)
    );
    drop(reopened);
    other.delete(second).await.unwrap();
    assert_eq!(store.latest(None).await.unwrap(), Some(first));
    assert!(
        matches!(store.load(second).await, Err(HarnessError::SessionNotFound(id)) if id == second)
    );
}

#[tokio::test]
async fn receipt_and_finished_follow_durable_writes() {
    let (directory, store, settings) = fixture();
    let mut handle = SessionHandle::new(store.clone(), settings.clone(), |_| {
        let model = ScriptedModel::with_responses([
            ModelResponse::ToolCalls(tool_call().into()),
            ModelResponse::FinalText("done".to_owned()),
        ]);
        Ok(Arc::new(model))
    })
    .await
    .unwrap();
    let session_id = handle.session_id();
    let id = handle
        .submit_round("question".to_owned())
        .await
        .unwrap()
        .unwrap();

    let reader = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    let request: String = reader
        .query_row(
            "SELECT request FROM rounds WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        matches!(serde_json::from_str::<RoundRequest>(&request).unwrap(), RoundRequest::Input(input) if input == "question")
    );

    loop {
        if let Event::Finished {
            id: finished,
            outcome,
        } = handle.next_event().await.unwrap()
        {
            assert_eq!(finished, id);
            assert!(matches!(outcome, RoundOutcome::Completed(text) if text == "done"));
            break;
        }
    }
    let stored = load_session(
        open_database(&directory.path().join(DATABASE_NAME)).unwrap(),
        session_id,
        None,
    )
    .unwrap();
    assert_eq!(stored.settings, settings);
    assert_eq!(
        stored.history.items,
        [
            HistoryItem::User("question".to_owned()),
            HistoryItem::ToolCallBatch(tool_call().into()),
            HistoryItem::ToolResult {
                call_id: "echo-1".to_owned(),
                text: "saved".to_owned(),
                is_error: false
            },
            HistoryItem::Assistant("done".to_owned()),
        ]
    );
    handle.join_with_events(|_| {}).await.unwrap();

    let reopened = SessionHandle::get(store.clone(), session_id, |restored| {
        assert_eq!(restored, &settings);
        Ok(Arc::new(ScriptedModel::default()))
    })
    .await
    .unwrap();
    assert_eq!(reopened.session_id(), session_id);
    reopened.join().await.unwrap();
}

#[tokio::test]
async fn failed_acceptance_does_not_acknowledge_a_round() {
    let (directory, store, settings) = fixture();
    let mut handle = SessionHandle::new(store.clone(), settings, |_| {
        Ok(Arc::new(ScriptedModel::default()))
    })
    .await
    .unwrap();
    let connection = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    connection.execute_batch(
        "CREATE TRIGGER fail_write BEFORE INSERT ON rounds BEGIN SELECT RAISE(ABORT, 'test write failure'); END;"
    ).unwrap();

    assert!(matches!(
        handle.submit_round("unsaved".to_owned()).await,
        Err(HarnessError::SessionStorage(source)) if source.is::<rusqlite::Error>()
    ));
    let stored = load_session(
        open_database(&directory.path().join(DATABASE_NAME)).unwrap(),
        handle.session_id(),
        None,
    )
    .unwrap();
    assert!(stored.history.items.is_empty());
    let revision: i64 = connection
        .query_row(
            "SELECT revision FROM sessions WHERE id = ?1",
            [handle.session_id().to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(revision, 0);
    tokio::time::timeout(Duration::from_secs(3), async {
        assert!(matches!(
            handle.next_event().await,
            Some(Event::SessionStopped {
                reason: SessionFailure::Storage
            })
        ));
        assert!(handle.next_event().await.is_none());
        assert!(matches!(
            handle.is_idle().await,
            Err(HarnessError::SessionClosed)
        ));
        handle.join().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_final_write_rolls_back_and_stops_the_queue() {
    let (directory, store, settings) = fixture();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    struct PausedModel {
        wait: tokio::sync::Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                tokio::sync::oneshot::Receiver<()>,
            )>,
        >,
    }
    impl crate::model::Model for PausedModel {
        async fn generate(&self, _: crate::model::Prompt) -> Result<ModelResponse> {
            let paused = self.wait.lock().await.take();
            if let Some((entered, wait)) = paused {
                entered.send(()).unwrap();
                wait.await.unwrap();
            }
            Ok(ModelResponse::FinalText("unsaved reply".to_owned()))
        }
    }

    let handle = SessionHandle::new(store.clone(), settings, |_| {
        Ok(Arc::new(PausedModel {
            wait: tokio::sync::Mutex::new(Some((entered, wait))),
        }))
    })
    .await
    .unwrap();
    let session_id = handle.session_id();
    let first = handle
        .submit_round("first".to_owned())
        .await
        .unwrap()
        .unwrap();
    started.await.unwrap();
    let second = handle
        .submit_round("second".to_owned())
        .await
        .unwrap()
        .unwrap();
    let connection = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    connection.execute_batch(
        "CREATE TRIGGER fail_final BEFORE INSERT ON history WHEN NEW.payload LIKE '%unsaved reply%' BEGIN SELECT RAISE(ABORT, 'test write failure'); END;"
    ).unwrap();
    release.send(()).unwrap();

    let mut failed = false;
    let mut stopped = false;
    handle
        .join_with_events(|event| match event {
            Event::Finished { id, outcome } => {
                assert!(!failed && !stopped);
                assert_eq!(id, first);
                assert!(matches!(
                    outcome,
                    RoundOutcome::Failed(HarnessError::SessionStorage(_))
                ));
                failed = true;
            }
            Event::Started(id) => assert_ne!(id, second),
            Event::SessionStopped { reason } => {
                assert!(failed && !stopped);
                assert_eq!(reason, SessionFailure::Storage);
                stopped = true;
            }
            _ => {}
        })
        .await
        .unwrap();
    assert!(stopped);
    let rows: Vec<String> = {
        let mut query = connection
            .prepare("SELECT status FROM rounds ORDER BY sequence")
            .unwrap();
        query
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(rows, ["running", "queued"]);
    let history_count: i64 = connection
        .query_row("SELECT count(*) FROM history", [], |row| row.get(0))
        .unwrap();
    assert_eq!(history_count, 1);
    let stored = store.load(session_id).await.unwrap();
    assert!(stored.history.transcript.is_empty());
    assert_eq!(
        stored.history.items,
        [
            HistoryItem::User("first".to_owned()),
            HistoryItem::RoundInterrupted(RoundInterruption::Incomplete)
        ]
    );
    drop(stored);
    let resumed = SessionHandle::get(store, session_id, |_| {
        Ok(Arc::new(ScriptedModel::default()))
    })
    .await;
    let resumed = resumed.unwrap();
    assert_eq!(resumed.session_id(), session_id);
    resumed.join().await.unwrap();
}

#[tokio::test]
async fn unknown_schema_and_id_only_records_are_reported() {
    let (directory, store, settings) = fixture();
    let id = SessionId::new();
    fs::write(directory.path().join(format!("{id}.session")), []).unwrap();
    assert!(matches!(store.load(id).await, Err(HarnessError::LegacySession(found)) if found == id));

    let database = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    database.execute_batch("PRAGMA user_version = 42;").unwrap();
    assert!(matches!(
        store.create(settings).await,
        Err(HarnessError::SessionSchema(42))
    ));
}

#[tokio::test]
async fn a_stale_session_cannot_commit_over_a_newer_revision() {
    let (directory, store, settings) = fixture();
    let mut first = store.create(settings).await.unwrap().writer;
    let mut stale = load_session(
        open_database(&directory.path().join(DATABASE_NAME)).unwrap(),
        first.id(),
        None,
    )
    .unwrap()
    .writer;
    first
        .apply(&RoundId::new(), Change::Queue(RoundRequest::Compact))
        .unwrap();

    for _ in 0..2 {
        assert!(matches!(
            stale.apply(&RoundId::new(), Change::Queue(RoundRequest::Compact)),
            Err(HarnessError::SessionWriteConflict)
        ));
    }
}

#[tokio::test]
async fn v1_database_keeps_its_original_dialogue_and_gains_context_defaults() {
    let (directory, store, settings) = fixture();
    let id = SessionId::new();
    let round = RoundId::new().to_string();
    let mut old_settings = serde_json::to_value(&settings).unwrap();
    old_settings.as_object_mut().unwrap().remove("context");
    let connection = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    connection
        .execute_batch(include_str!("schema.sql"))
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (id, settings) VALUES (?1, ?2)",
            params![id.to_string(), old_settings.to_string()],
        )
        .unwrap();
    let request = RoundRequest::Input("old question".to_owned());
    connection
        .execute(
            "INSERT INTO rounds (id, session_id, request, status) VALUES (?1, ?2, ?3, 'completed')",
            params![
                round,
                id.to_string(),
                serde_json::to_string(&request).unwrap()
            ],
        )
        .unwrap();
    for item in [
        HistoryItem::User("old question".to_owned()),
        HistoryItem::ToolCall(tool_call()),
        HistoryItem::ToolResult {
            call_id: "echo-1".to_owned(),
            text: "saved".to_owned(),
            is_error: false,
        },
        HistoryItem::Assistant("old answer".to_owned()),
    ] {
        connection
            .execute(
                "INSERT INTO history (session_id, round_id, payload) VALUES (?1, ?2, ?3)",
                params![id.to_string(), round, serde_json::to_string(&item).unwrap()],
            )
            .unwrap();
    }

    let stored = store.load(id).await.unwrap();
    assert_eq!(stored.settings, settings);
    assert!(stored.summary.is_none());
    assert_eq!(stored.history.transcript.len(), 1);
    assert_eq!(stored.history.transcript[0].reply, "old answer");
    assert!(matches!(
        &stored.history.items[1..3],
        [HistoryItem::ToolCall(call), HistoryItem::ToolResult { call_id, .. }] if call.id == *call_id
    ));
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
}

#[tokio::test]
async fn cancelled_status_and_interruption_marker_commit_atomically() {
    let (directory, store, settings) = fixture();
    let StoredSession { mut writer, .. } = store.create(settings).await.unwrap();
    let session = writer.id();
    let round = RoundId::new();
    let request = RoundRequest::Input("cancel this round".to_owned());
    writer
        .apply(&round, Change::Queue(request.clone()))
        .unwrap();
    writer.apply(&round, Change::Start(request)).unwrap();

    let database = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail_marker BEFORE INSERT ON history
         WHEN json_type(NEW.payload, '$.round_interrupted') IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'interruption marker did not commit'); END;",
        )
        .unwrap();
    let finish = || Change::Finish {
        status: FinalStatus::Cancelled,
        history: Vec::new(),
        input_rejected: false,
        summary: None,
    };
    assert!(matches!(
        writer.apply(&round, finish()),
        Err(HarnessError::SessionStorage(_))
    ));
    let status = || {
        database
            .query_row(
                "SELECT status FROM rounds WHERE id = ?1",
                [round.to_string()],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    assert_eq!(status(), "running");
    let markers = || {
        database.query_row(
        "SELECT COUNT(*) FROM history WHERE round_id = ?1 AND json_type(payload, '$.round_interrupted') IS NOT NULL",
        [round.to_string()], |row| row.get::<_, i64>(0)
    ).unwrap()
    };
    assert_eq!(markers(), 0);

    database.execute_batch("DROP TRIGGER fail_marker;").unwrap();
    let update = writer.apply(&round, finish()).unwrap();
    let marker = HistoryItem::RoundInterrupted(RoundInterruption::Cancelled);
    assert_eq!(
        update.history.items.as_slice(),
        std::slice::from_ref(&marker)
    );
    assert_eq!(status(), "cancelled");
    assert_eq!(markers(), 1);
    drop(writer);

    for _ in 0..2 {
        let stored = store.load(session).await.unwrap();
        assert_eq!(
            stored.history.items,
            [
                HistoryItem::User("cancel this round".to_owned()),
                marker.clone()
            ]
        );
        assert!(stored.history.transcript.is_empty());
    }
    assert_eq!(markers(), 1);
}

#[tokio::test]
async fn upgrading_v3_backfills_only_cancelled_dialogue_markers() {
    let (directory, store, settings) = fixture();
    let db = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(include_str!("migration_v2.sql")).unwrap();
    db.execute_batch(include_str!("migration_v3.sql")).unwrap();
    let session = SessionId::new();
    let stored = create_session(db, session, settings, None).unwrap();
    let connection = Connection::open(directory.path().join(DATABASE_NAME)).unwrap();
    let mut writer = stored.writer;
    let input = RoundId::new();
    let compact = RoundId::new();
    for (round, request) in [
        (
            &input,
            RoundRequest::Input("old cancelled question".to_owned()),
        ),
        (&compact, RoundRequest::Compact),
    ] {
        writer.apply(round, Change::Queue(request.clone())).unwrap();
        writer.apply(round, Change::Start(request)).unwrap();
        connection
            .execute(
                "UPDATE rounds SET status = 'cancelled' WHERE id = ?1",
                [round.to_string()],
            )
            .unwrap();
    }
    drop(writer);
    for _ in 0..2 {
        let restored = store.load(session).await.unwrap();
        assert_eq!(
            restored.history.items,
            [
                HistoryItem::User("old cancelled question".to_owned()),
                HistoryItem::RoundInterrupted(RoundInterruption::Cancelled),
            ]
        );
        assert!(restored.history.transcript.is_empty());
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM history WHERE json_type(payload, '$.round_interrupted') IS NOT NULL",
            [], |row| row.get(0)
        ).unwrap();
        assert_eq!(count, 1);
    }
}
