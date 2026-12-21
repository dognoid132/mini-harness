use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
};

use rusqlite::Connection;
use tokio::sync::{Notify, mpsc, oneshot};

use crate::{
    ContextLimits, Event, HarnessError, Op, Result, RoundId, RoundOutcome, SessionHandle,
    SessionSettings, SessionStore,
    model::{HistoryItem, Model, ModelResponse, Prompt, ToolCall},
};

mod boundaries;

enum Response {
    Text(String),
    Tool(ToolCall),
    Deferred(oneshot::Receiver<Result<ModelResponse>>),
    Wait(Arc<Notify>),
}

struct RecordingModel {
    responses: Mutex<VecDeque<Response>>,
    prompts: mpsc::UnboundedSender<Prompt>,
}

impl Model for RecordingModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        self.prompts.send(prompt).unwrap();
        let response = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        match response {
            Response::Text(text) => Ok(ModelResponse::FinalText(text)),
            Response::Tool(call) => Ok(ModelResponse::ToolCalls(call.into())),
            Response::Deferred(response) => response.await.unwrap(),
            Response::Wait(started) => {
                started.notify_one();
                std::future::pending().await
            }
        }
    }
}

fn model(responses: Vec<Response>) -> (Arc<RecordingModel>, mpsc::UnboundedReceiver<Prompt>) {
    let (prompts, observed) = mpsc::unbounded_channel();
    (
        Arc::new(RecordingModel {
            responses: Mutex::new(responses.into()),
            prompts,
        }),
        observed,
    )
}

fn text(text: &str) -> Response {
    Response::Text(text.to_owned())
}

async fn outcome(handle: &mut SessionHandle, expected: &RoundId) -> RoundOutcome {
    loop {
        if let Event::Finished { id, outcome } = handle.next_event().await.unwrap() {
            assert_eq!(&id, expected);
            return outcome;
        }
    }
}

async fn ask(handle: &mut SessionHandle, question: &str) -> RoundOutcome {
    let id = handle
        .submit_round(question.to_owned())
        .await
        .unwrap()
        .unwrap();
    outcome(handle, &id).await
}

async fn compact(handle: &mut SessionHandle) -> RoundOutcome {
    let id = handle.submit_op(Op::Compact).await.unwrap().unwrap();
    outcome(handle, &id).await
}

fn saved_summary(directory: &Path) -> (i64, String) {
    Connection::open(directory.join("sessions.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT through_round, text FROM session_summaries",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn source(prompt: &Prompt) -> &str {
    match prompt.history.as_slice() {
        [HistoryItem::User(text)] => text,
        _ => panic!("expected a bounded summary request"),
    }
}

#[tokio::test]
async fn oversized_input_is_rejected_before_sampling_and_can_be_retried_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let mut settings = SessionSettings::new(directory.path().to_path_buf());
    settings.context = ContextLimits {
        window_tokens: 1_200,
        reply_tokens: 64,
        summary_tokens: 64,
        safety_margin: 32,
        keep_recent_rounds: 2,
    };
    let (model, mut prompts) = model(vec![text("short reply")]);
    let mut handle = SessionHandle::new(store.clone(), settings, |_| Ok(model.clone()))
        .await
        .unwrap();
    let id = handle.session_id();
    let oversized = "大型输入\nfn example() {}\n".repeat(1_000);
    assert!(matches!(
        ask(&mut handle, &oversized).await,
        RoundOutcome::Failed(HarnessError::ContextBudgetExceeded { estimated, limit: 1_104, before_first_sample: true })
            if estimated > 1_104
    ));
    assert!(prompts.try_recv().is_err());
    handle.join_with_events(|_| {}).await.unwrap();

    handle = SessionHandle::get(store, id, |_| Ok(model)).await.unwrap();
    assert!(matches!(
        ask(&mut handle, "short retry").await,
        RoundOutcome::Completed(_)
    ));
    let prompt = prompts.try_recv().unwrap();
    assert_eq!(
        prompt.history.as_slice(),
        [HistoryItem::User("short retry".to_owned())]
    );
    assert_eq!(prompt.max_output_tokens, 64);
    handle.join_with_events(|_| {}).await.unwrap();

    let database = Connection::open(directory.path().join("sessions.sqlite3")).unwrap();
    let (raw, rejected): (String, bool) = database.query_row(
        "SELECT history.payload, rounds.input_rejected FROM history JOIN rounds ON rounds.id = history.round_id ORDER BY history.sequence LIMIT 1",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert!(rejected);
    assert_eq!(
        serde_json::from_str::<HistoryItem>(&raw).unwrap(),
        HistoryItem::User(oversized)
    );
}

#[tokio::test]
async fn repeated_compact_advances_the_boundary_and_resume_keeps_the_transcript() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let mut settings = SessionSettings::new(directory.path().to_path_buf());
    settings.context = ContextLimits {
        window_tokens: 4_000,
        reply_tokens: 48,
        summary_tokens: 2_870,
        safety_margin: 50,
        keep_recent_rounds: 2,
    };
    let mut responses: Vec<_> = (1..=6)
        .map(|i| Response::Text(format!("reply {i}")))
        .collect();
    responses.insert(
        0,
        Response::Tool(ToolCall {
            id: "old-call".to_owned(),
            name: "echo".to_owned(),
            arguments: r#"{"text":"finding"}"#.to_owned(),
            assistant_text: None,
        }),
    );
    responses.extend([
        text("User constrained the first change."),
        text("First and second constraints."),
        text("followed up"),
    ]);
    let (model, mut prompts) = model(responses);
    let mut handle = SessionHandle::new(store.clone(), settings, |_| Ok(model.clone()))
        .await
        .unwrap();
    let session_id = handle.session_id();
    let questions: Vec<_> = (1..=6)
        .map(|i| format!("question-{i}: {}", "important ".repeat(35)))
        .collect();
    for question in &questions {
        assert!(matches!(
            ask(&mut handle, question).await,
            RoundOutcome::Completed(_)
        ));
        prompts.try_recv().unwrap();
    }

    prompts.try_recv().unwrap(); // The first dialogue sampled twice.
    assert!(matches!(
        compact(&mut handle).await,
        RoundOutcome::Completed(_)
    ));
    let first_request = prompts.try_recv().unwrap();
    assert!(source(&first_request).contains("question-1"));
    assert!(!source(&first_request).contains("question-2"));
    assert!(source(&first_request).contains(r#""calls":[{"id":"old-call""#));
    assert!(source(&first_request).contains(r#""tool_result":{"call_id":"old-call""#));
    assert!(first_request.tools.is_empty());
    assert_eq!(first_request.max_output_tokens, 2_870);
    assert_eq!(first_request.summary, None);
    let first = saved_summary(directory.path());

    assert!(matches!(
        compact(&mut handle).await,
        RoundOutcome::Completed(_)
    ));
    let second_request = prompts.try_recv().unwrap();
    assert_eq!(second_request.summary, Some(first.1));
    assert!(source(&second_request).contains("question-2"));
    assert!(!source(&second_request).contains("question-1"));
    assert!(!source(&second_request).contains("question-3"));
    let second = saved_summary(directory.path());
    assert!(second.0 > first.0);

    handle.join_with_events(|_| {}).await.unwrap();
    handle = SessionHandle::get(store, session_id, |_| Ok(model))
        .await
        .unwrap();
    let transcript = handle.take_resume_transcript();
    assert_eq!(
        transcript
            .iter()
            .map(|turn| &turn.prompt)
            .collect::<Vec<_>>(),
        questions.iter().collect::<Vec<_>>()
    );

    assert!(matches!(
        ask(&mut handle, "next").await,
        RoundOutcome::Completed(_)
    ));
    let next = prompts.try_recv().unwrap();
    assert_eq!(next.summary, Some(second.1));
    assert!(!next.history.iter().any(|item| matches!(
        item,
        HistoryItem::ToolCall(_) | HistoryItem::ToolCallBatch(_) | HistoryItem::ToolResult { .. }
    )));
    let users: Vec<_> = next
        .history
        .iter()
        .filter_map(|item| match item {
            HistoryItem::User(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let mut expected: Vec<_> = questions[2..].iter().map(String::as_str).collect();
    expected.push("next");
    assert_eq!(users, expected);
    handle.join_with_events(|_| {}).await.unwrap();
}

fn seed_question(question: &str) -> String {
    format!("{question}: {}", "prior context ".repeat(20))
}

async fn seed_summary(handle: &mut SessionHandle) {
    for question in ["first", "second", "third"] {
        let material = seed_question(question);
        assert!(matches!(
            ask(handle, &material).await,
            RoundOutcome::Completed(_)
        ));
    }
    assert!(matches!(compact(handle).await, RoundOutcome::Completed(_)));
    assert!(matches!(
        ask(handle, "fourth").await,
        RoundOutcome::Completed(_)
    ));
}

#[tokio::test]
async fn cancelling_or_timing_out_compact_preserves_the_current_summary() {
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let mut settings = SessionSettings::new(directory.path().to_path_buf());
    settings.model.request_timeout = Duration::from_millis(250);
    let started = Arc::new(Notify::new());
    let (model, mut prompts) = model(vec![
        text("a"),
        text("b"),
        text("c"),
        text("original summary"),
        text("d"),
        Response::Wait(Arc::clone(&started)),
        Response::Wait(Arc::clone(&started)),
        text("still using original"),
    ]);
    let mut handle = SessionHandle::new(store, settings, |_| Ok(model))
        .await
        .unwrap();
    seed_summary(&mut handle).await;
    let before = saved_summary(directory.path());
    for _ in 0..5 {
        prompts.try_recv().unwrap();
    }

    let id = handle.submit_op(Op::Compact).await.unwrap().unwrap();
    started.notified().await;
    handle
        .submit_op(Op::Cancel {
            round_id: id.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&mut handle, &id).await,
        RoundOutcome::Cancelled
    ));
    assert_eq!(saved_summary(directory.path()), before);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), compact(&mut handle))
            .await
            .expect("the hanging summary request did not time out"),
        RoundOutcome::Failed(HarnessError::ModelTimeout)
    ));
    assert_eq!(saved_summary(directory.path()), before);

    assert!(matches!(
        ask(&mut handle, "continue").await,
        RoundOutcome::Completed(_)
    ));
    prompts.try_recv().unwrap();
    prompts.try_recv().unwrap();
    let follow_up = prompts.try_recv().unwrap();
    assert_eq!(follow_up.summary, Some(before.1));
    assert!(
        !follow_up
            .history
            .iter()
            .any(|item| matches!(item, HistoryItem::RoundInterrupted(_)))
    );
    handle.join_with_events(|_| {}).await.unwrap();
}

#[tokio::test]
async fn failed_summary_write_rolls_back_the_terminal_status_and_keeps_the_old_summary() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let settings = SessionSettings::new(directory.path().to_path_buf());
    let (model, mut prompts) = model(vec![
        text("a"),
        text("b"),
        text("c"),
        text("old summary"),
        text("d"),
        text("merged"),
        text("reopened"),
    ]);
    let mut handle = SessionHandle::new(store.clone(), settings, |_| Ok(model.clone()))
        .await
        .unwrap();
    let session_id = handle.session_id();
    seed_summary(&mut handle).await;
    let before = saved_summary(directory.path());

    let database = Connection::open(directory.path().join("sessions.sqlite3")).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER reject_summary BEFORE UPDATE ON session_summaries
         BEGIN SELECT RAISE(ABORT, 'summary write failed'); END;",
        )
        .unwrap();
    let id = handle.submit_op(Op::Compact).await.unwrap().unwrap();
    assert!(matches!(
        outcome(&mut handle, &id).await,
        RoundOutcome::Failed(HarnessError::SessionStorage(_))
    ));
    assert_eq!(saved_summary(directory.path()), before);
    let status: String = database
        .query_row(
            "SELECT status FROM rounds WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "running");
    handle.join_with_events(|_| {}).await.unwrap();

    for _ in 0..6 {
        prompts.try_recv().unwrap();
    }
    handle = SessionHandle::get(store, session_id, |_| Ok(model))
        .await
        .unwrap();
    assert!(matches!(
        ask(&mut handle, "after failure").await,
        RoundOutcome::Completed(_)
    ));
    assert_eq!(prompts.try_recv().unwrap().summary, Some(before.1));
    handle.join_with_events(|_| {}).await.unwrap();
}
