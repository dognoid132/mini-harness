use std::{future, sync::Arc, time::Duration};

use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{HistoryItem, Model, ModelResponse, Prompt, ScriptedModel, request_model};
use crate::{
    Event, HarnessError, Op, Result, RoundOutcome, SessionHandle, SessionSettings, SessionStore,
};

#[tokio::test]
async fn scripted_model_accepts_its_own_persisted_model_settings() {
    let store = SessionStore::in_memory();
    let mut settings = SessionSettings::new(std::env::current_dir().unwrap());
    let saved = serde_json::json!({
        "name": "fixture-model",
        "request_timeout": {"secs": 7, "nanos": 123}
    });
    settings.model = serde_json::from_value(saved.clone()).unwrap();
    let scripted = |_: &SessionSettings| Ok(Arc::new(ScriptedModel::default()));
    let handle = SessionHandle::new(store.clone(), settings, scripted)
        .await
        .unwrap();
    let id = handle.session_id();
    handle.submit_round("first".into()).await.unwrap();
    handle.join().await.unwrap();
    let mut resumed = SessionHandle::get(store, id, |settings| {
        assert_eq!(serde_json::to_value(&settings.model).unwrap(), saved);
        scripted(settings)
    })
    .await
    .unwrap();
    assert_eq!(
        resumed.take_resume_transcript()[0].reply,
        "mock reply: first"
    );
    resumed.join().await.unwrap();
}

#[derive(Clone, Copy)]
enum Fault {
    Timeout,
    Cancel,
    Error,
    Panic,
}

impl Fault {
    fn assert_outcome(self, outcome: RoundOutcome) {
        match (self, outcome) {
            (Self::Timeout, RoundOutcome::Failed(HarnessError::ModelTimeout))
            | (Self::Cancel, RoundOutcome::Cancelled)
            | (Self::Error, RoundOutcome::Failed(HarnessError::ModelHttp { status: 503 })) => {}
            (Self::Panic, RoundOutcome::Failed(HarnessError::WorkerJoin(error))) => {
                assert!(error.is_panic());
            }
            _ => panic!("unexpected outcome for the first round"),
        }
    }
}

struct ProbeModel {
    fault: Fault,
    started: Notify,
    release: Notify,
    dropped: CancellationToken,
}

impl Model for ProbeModel {
    fn supports_tool_calls(&self) -> bool {
        false
    }

    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        assert!(prompt.tools.is_empty());
        if matches!(prompt.history.last(), Some(HistoryItem::User(text)) if text == "next") {
            assert!(self.dropped.is_cancelled(), "previous request still alive");
            return Ok(ModelResponse::FinalText("recovered".into()));
        }

        let _on_drop = self.dropped.clone().drop_guard();
        self.started.notify_one();
        self.release.notified().await;
        match self.fault {
            Fault::Timeout | Fault::Cancel => future::pending().await,
            Fault::Error => Err(HarnessError::ModelHttp { status: 503 }),
            Fault::Panic => panic!("injected model panic"),
        }
    }
}

async fn check_recovery(fault: Fault) {
    let model = Arc::new(ProbeModel {
        fault,
        started: Notify::new(),
        release: Notify::new(),
        dropped: CancellationToken::new(),
    });
    let mut settings = SessionSettings::new(std::env::current_dir().unwrap());
    // The test must fail before the supervisor can force-abort an uncooperative request.
    settings.execution.cancel_grace = Duration::from_secs(30);
    if matches!(fault, Fault::Timeout) {
        settings.model.request_timeout = Duration::from_millis(100);
    }
    let handle = SessionHandle::new(SessionStore::in_memory(), settings, |_| Ok(model.clone()))
        .await
        .unwrap();
    let first = handle.submit_round("first".into()).await.unwrap().unwrap();
    model.started.notified().await;
    let next = handle.submit_round("next".into()).await.unwrap().unwrap();
    if matches!(fault, Fault::Cancel) {
        handle
            .submit_op(Op::Cancel {
                round_id: first.clone(),
            })
            .await
            .unwrap();
    } else {
        model.release.notify_one();
    }

    let mut finished = Vec::new();
    handle
        .join_with_events(|event| match event {
            Event::Finished { id, outcome } if id == first => {
                assert!(model.dropped.is_cancelled());
                fault.assert_outcome(outcome);
                finished.push(id);
            }
            Event::Started(id) if id == next => assert_eq!(finished, std::slice::from_ref(&first)),
            Event::Finished { id, outcome } => {
                assert!(matches!(outcome, RoundOutcome::Completed(text) if text == "recovered"));
                finished.push(id);
            }
            Event::Queued(_) | Event::Started(_) => {}
            _ => panic!("unexpected event from text-only session"),
        })
        .await
        .unwrap();
    assert_eq!(finished, [first, next]);
}

#[tokio::test]
async fn prior_cancellation_wins_without_consuming_a_ready_response() {
    let model = ScriptedModel::with_responses([ModelResponse::FinalText("ready".into())]);
    let prompt = Prompt {
        history: Arc::new(vec![HistoryItem::User("first".into())]),
        instructions: None,
        summary: None,
        max_output_tokens: 64,
        step: 1,
        tools: vec![],
    };
    let limit = Duration::from_secs(1);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        request_model(&model, prompt.clone(), limit, &cancelled)
            .await
            .unwrap()
            .is_none()
    );
    let response = request_model(&model, prompt, limit, &CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(response, Some(ModelResponse::FinalText(text)) if text == "ready"));
}

#[tokio::test]
async fn hanging_request_times_out_and_releases_the_queue() {
    timeout(Duration::from_secs(5), check_recovery(Fault::Timeout))
        .await
        .unwrap();
}

#[tokio::test]
async fn cancellation_drops_the_request_before_the_next_round() {
    timeout(Duration::from_secs(5), check_recovery(Fault::Cancel))
        .await
        .unwrap();
}

#[tokio::test]
async fn adapter_error_reaches_the_caller_and_releases_the_queue() {
    timeout(Duration::from_secs(5), check_recovery(Fault::Error))
        .await
        .unwrap();
}

#[tokio::test]
async fn supervisor_handles_model_panic_and_releases_the_queue() {
    timeout(Duration::from_secs(5), check_recovery(Fault::Panic))
        .await
        .unwrap();
}
