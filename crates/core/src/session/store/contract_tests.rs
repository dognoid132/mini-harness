use std::{path::Path, sync::Mutex, time::Duration};

use super::*;
use crate::{
    Event, Op, SessionFailure, SessionHandle,
    context_manager::RoundInterruption,
    model::{Model, ModelResponse, Prompt, ScriptedModel, ToolCall},
    tools::ToolMode,
};

fn stores(root: &Path) -> [SessionStore; 2] {
    [
        SessionStore::new(root.join("sqlite")),
        SessionStore::in_memory(),
    ]
}

fn input(text: &str) -> RoundRequest {
    RoundRequest::Input(text.to_owned())
}

fn start(writer: &mut dyn StoreWriter, request: RoundRequest) -> RoundId {
    let id = RoundId::new();
    writer.apply(&id, Change::Queue(request.clone())).unwrap();
    writer.apply(&id, Change::Start(request)).unwrap();
    id
}

fn finish(status: FinalStatus) -> Change {
    Change::Finish {
        status,
        history: vec![],
        input_rejected: false,
        summary: None,
    }
}

fn batch(ids: &[&str]) -> ToolBatch {
    ToolBatch {
        assistant_text: None,
        calls: ids
            .iter()
            .map(|id| ToolCall {
                id: id.to_string(),
                name: "echo".to_owned(),
                arguments: format!(r#"{{"text":"{id}"}}"#),
                assistant_text: None,
            })
            .collect(),
    }
}

fn begin(id: &str) -> Change {
    Change::ToolStarted {
        step: 1,
        call_id: id.to_owned(),
    }
}

fn result(id: &str) -> Change {
    Change::ToolResult(ToolCompletion {
        step: 1,
        call_id: id.to_owned(),
        text: id.to_owned(),
        outcome: ToolCallOutcome::Succeeded,
    })
}

#[tokio::test]
async fn session_lease_covers_create_load_and_delete() {
    let temp = tempfile::tempdir().unwrap();
    for store in stores(temp.path()) {
        let settings = SessionSettings::new(temp.path().to_owned());
        let other = store.clone();
        assert_eq!(store.latest(None).await.unwrap(), None);
        let first = store.create(settings.clone()).await.unwrap().writer.id();
        let second = store.create(settings).await.unwrap();
        let id = second.writer.id();
        assert_eq!(other.latest(Some(id)).await.unwrap(), Some(first));
        assert!(
            matches!(other.load(id).await, Err(HarnessError::SessionInUse(found)) if found == id)
        );
        drop(second);
        let opened = other.load(id).await.unwrap();
        assert!(
            matches!(store.delete(id).await, Err(HarnessError::SessionInUse(found)) if found == id)
        );
        drop(opened);
        store.delete(id).await.unwrap();
        assert!(
            matches!(other.load(id).await, Err(HarnessError::SessionNotFound(found)) if found == id)
        );
        assert_eq!(other.latest(None).await.unwrap(), Some(first));
    }
}

#[tokio::test]
async fn failed_workspace_check_releases_the_writer() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    for store in stores(temp.path()) {
        std::fs::create_dir(&workspace).unwrap();
        let id = store
            .create(SessionSettings::new(workspace.clone()))
            .await
            .unwrap()
            .writer
            .id();
        std::fs::remove_dir(&workspace).unwrap();
        assert!(matches!(
            store.load(id).await,
            Err(HarnessError::SessionWorkspace { .. })
        ));
        std::fs::create_dir(&workspace).unwrap();
        assert_eq!(store.load(id).await.unwrap().writer.id(), id);
        std::fs::remove_dir(&workspace).unwrap();
    }
}

#[tokio::test]
async fn a_step_has_one_batch_and_call_ids_are_scoped_to_that_step() {
    let temp = tempfile::tempdir().unwrap();
    for store in stores(temp.path()) {
        let mut writer = store
            .create(SessionSettings::new(temp.path().to_owned()))
            .await
            .unwrap()
            .writer;
        let session = writer.id();
        let id = start(&mut *writer, input("retry"));
        let register = |step, name: &str| Change::ToolBatch {
            step,
            batch: batch(&[name]),
        };
        writer.apply(&id, register(1, "call")).unwrap();
        let rejected = ToolCompletion {
            step: 1,
            call_id: "call".to_owned(),
            outcome: ToolCallOutcome::Rejected,
            text: "not available".to_owned(),
        };
        let update = writer.apply(&id, Change::ToolResult(rejected)).unwrap();
        assert!(matches!(
            update.history.items.last(),
            Some(HistoryItem::ToolResult { is_error: true, .. })
        ));
        assert!(matches!(
            writer.apply(&id, register(1, "other")),
            Err(HarnessError::SessionStorage(_))
        ));
        writer.apply(&id, register(2, "call")).unwrap();
        writer
            .apply(
                &id,
                Change::ToolStarted {
                    step: 2,
                    call_id: "call".to_owned(),
                },
            )
            .unwrap();
        let update = writer
            .apply(&id, finish(FinalStatus::Failed("model failed".to_owned())))
            .unwrap();
        assert_eq!(update.tool_completions.len(), 1);
        assert_eq!(update.tool_completions[0].outcome, ToolCallOutcome::Failed);
        drop(writer);
        let saved = store.load(session).await.unwrap();
        assert!(saved.history.transcript.is_empty());
        assert_eq!(saved.history.items.len(), 5);
        assert_eq!(&saved.history.items[3..], update.history.items);
    }
}

#[tokio::test]
async fn invalid_transitions_roll_back_and_cancel_completes_the_batch_in_order() {
    let temp = tempfile::tempdir().unwrap();
    for store in stores(temp.path()) {
        let mut writer = store
            .create(SessionSettings::new(temp.path().to_owned()))
            .await
            .unwrap()
            .writer;
        let session = writer.id();
        let id = start(&mut *writer, input("cancel"));
        assert!(
            writer
                .apply(&id, Change::Start(input("duplicate")))
                .is_err()
        );
        let register = |ids: &[&str]| Change::ToolBatch {
            step: 1,
            batch: batch(ids),
        };
        assert!(writer.apply(&id, register(&["a", "a"])).is_err());
        writer.apply(&id, register(&["a", "b", "c"])).unwrap();
        assert!(writer.apply(&id, begin("b")).is_err());
        assert!(writer.apply(&id, result("a")).is_err());
        writer.apply(&id, begin("a")).unwrap();
        let partial = writer.apply(&id, result("a")).unwrap();
        assert!(partial.history.items.is_empty());
        assert_eq!(partial.tool_completions[0].call_id, "a");
        assert!(writer.apply(&id, result("a")).is_err());
        assert!(writer.apply(&id, register(&["new"])).is_err());
        writer.apply(&id, begin("b")).unwrap();
        assert!(writer.apply(&id, finish(FinalStatus::Completed)).is_err());
        let update = writer.apply(&id, finish(FinalStatus::Cancelled)).unwrap();
        assert_eq!(
            update
                .tool_completions
                .iter()
                .map(|call| (call.call_id.as_str(), call.outcome))
                .collect::<Vec<_>>(),
            [
                ("b", ToolCallOutcome::Cancelled),
                ("c", ToolCallOutcome::NotStarted)
            ]
        );
        assert!(writer.apply(&id, finish(FinalStatus::Cancelled)).is_err());
        drop(writer);

        let restored = store.load(session).await.unwrap();
        assert!(restored.history.transcript.is_empty());
        assert_eq!(&restored.history.items[1..], update.history.items);
        assert!(matches!(restored.history.items.as_slice(), [
            HistoryItem::User(user), HistoryItem::ToolCallBatch(saved),
            HistoryItem::ToolResult { call_id: a, is_error: false, .. },
            HistoryItem::ToolResult { call_id: b, is_error: true, .. },
            HistoryItem::ToolResult { call_id: c, is_error: true, .. },
            HistoryItem::RoundInterrupted(RoundInterruption::Cancelled),
        ] if user == "cancel" && saved == &batch(&["a","b","c"]) && a == "a" && b == "b" && c == "c"));
    }
}

#[tokio::test]
async fn incomplete_round_restores_only_paired_results_and_skips_queued_work() {
    let temp = tempfile::tempdir().unwrap();
    for store in stores(temp.path()) {
        let mut writer = store
            .create(SessionSettings::new(temp.path().to_owned()))
            .await
            .unwrap()
            .writer;
        let session = writer.id();
        let id = start(&mut *writer, input("interrupted"));
        writer
            .apply(
                &id,
                Change::ToolBatch {
                    step: 1,
                    batch: batch(&["done", "unknown"]),
                },
            )
            .unwrap();
        writer.apply(&id, begin("done")).unwrap();
        writer.apply(&id, result("done")).unwrap();
        writer.apply(&id, begin("unknown")).unwrap();
        writer
            .apply(&RoundId::new(), Change::Queue(input("queued")))
            .unwrap();
        drop(writer);

        for _ in 0..2 {
            let restored = store.load(session).await.unwrap();
            assert!(restored.history.transcript.is_empty());
            assert_eq!(
                restored.history.items,
                [
                    HistoryItem::User("interrupted".to_owned()),
                    HistoryItem::ToolCallBatch(batch(&["done"])),
                    HistoryItem::ToolResult {
                        call_id: "done".to_owned(),
                        text: "done".to_owned(),
                        is_error: false
                    },
                    HistoryItem::RoundInterrupted(RoundInterruption::Incomplete),
                ]
            );
        }
    }
}

#[tokio::test]
async fn stale_summary_keeps_the_previous_checkpoint() {
    let temp = tempfile::tempdir().unwrap();
    for store in stores(temp.path()) {
        let mut writer = store
            .create(SessionSettings::new(temp.path().to_owned()))
            .await
            .unwrap()
            .writer;
        let session = writer.id();
        let mut sequences = Vec::new();
        for question in ["one", "two", "three"] {
            let id = start(&mut *writer, input(question));
            let update = writer
                .apply(
                    &id,
                    Change::Finish {
                        status: FinalStatus::Completed,
                        history: vec![HistoryItem::Assistant("answer".to_owned())],
                        input_rejected: false,
                        summary: None,
                    },
                )
                .unwrap();
            sequences.push(update.history.sequence.unwrap());
        }
        let summary = |through_round| Summary {
            through_round,
            text: "summary".to_owned(),
        };
        let save = |index: usize| Change::Finish {
            status: FinalStatus::Completed,
            history: vec![],
            input_rejected: false,
            summary: Some(SummaryCandidate {
                summary: summary(sequences[index]),
                previous_through: None,
                source_round: sequences[2],
            }),
        };
        let first = start(&mut *writer, RoundRequest::Compact);
        writer.apply(&first, save(0)).unwrap();
        let second = start(&mut *writer, RoundRequest::Compact);
        assert!(matches!(
            writer.apply(&second, save(1)),
            Err(HarnessError::StaleSummary)
        ));
        writer
            .apply(&second, finish(FinalStatus::Cancelled))
            .unwrap();
        drop(writer);
        let restored = store.load(session).await.unwrap();
        assert_eq!(restored.summary, Some(summary(sequences[0])));
        assert_eq!(restored.history.transcript.len(), 3);
        assert_eq!(restored.history.items.len(), 6);
    }
}

struct Recorder {
    model: ScriptedModel,
    prompts: Mutex<Vec<serde_json::Value>>,
}

impl Model for Recorder {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        self.prompts.lock().unwrap().push(serde_json::json!({
            "instructions": prompt.instructions,
            "history": prompt.history.as_slice(),
            "summary": prompt.summary,
            "tools": prompt.tools,
            "step": prompt.step,
            "limit": prompt.max_output_tokens,
        }));
        self.model.generate(prompt).await
    }
}

async fn run(handle: &mut SessionHandle, id: &RoundId, events: &mut Vec<String>) {
    loop {
        let event = handle.next_event().await.unwrap();
        let (actual, name) = match event {
            Event::Queued(id) => (id, "queued".to_owned()),
            Event::Started(id) => (id, "started".to_owned()),
            Event::ToolStarted {
                id,
                step,
                name,
                call_id,
            } => (id, format!("start {step} {name} {call_id}")),
            Event::ToolFinished {
                id,
                step,
                call_id,
                outcome,
                text,
            } => (id, format!("end {step} {call_id} {outcome:?} {text}")),
            Event::Finished {
                id: actual,
                outcome: RoundOutcome::Completed(reply),
            } => {
                assert_eq!(&actual, id);
                events.push(format!("finished {reply}"));
                return;
            }
            Event::Finished {
                outcome: RoundOutcome::Failed(error),
                ..
            } => panic!("{error}"),
            _ => panic!("unexpected session event"),
        };
        assert_eq!(&actual, id);
        events.push(name);
    }
}

async fn conversation(store: SessionStore, root: &Path) -> (Vec<String>, Vec<serde_json::Value>) {
    let text = |reply: &str| ModelResponse::FinalText(reply.to_owned());
    let model = Arc::new(Recorder {
        model: ScriptedModel::with_responses([
            ModelResponse::ToolCalls(batch(&["left", "right"])),
            text("first"),
            text("second"),
            text("third"),
            text("summary"),
            text("follow-up"),
        ]),
        prompts: Mutex::default(),
    });
    let mut settings = SessionSettings::new(root.to_owned());
    settings.instructions = Some("Answer briefly".to_owned());
    settings.exec.profile = crate::ExecProfile::Build;
    settings.exec.command_timeout = Some(Duration::from_secs(17));
    let mut handle = SessionHandle::new(store.clone(), settings.clone(), |_| Ok(model.clone()))
        .await
        .unwrap();
    let session = handle.session_id();
    let mut events = Vec::new();
    let mut ids = Vec::new();
    for question in ["one", "two", "three"] {
        let id = handle
            .submit_round(question.to_owned())
            .await
            .unwrap()
            .unwrap();
        run(&mut handle, &id, &mut events).await;
        ids.push(id);
    }
    let compact = handle.submit_op(Op::Compact).await.unwrap().unwrap();
    run(&mut handle, &compact, &mut events).await;
    settings.tools.mode = ToolMode::OnDemand;
    handle
        .submit_op(Op::SetToolMode {
            mode: settings.tools.mode,
        })
        .await
        .unwrap();
    handle.join().await.unwrap();

    let mut resumed = SessionHandle::get(store, session, |saved| {
        assert_eq!(saved, &settings);
        Ok(model.clone())
    })
    .await
    .unwrap();
    let transcript = resumed.take_resume_transcript();
    assert_eq!(
        transcript
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        ids
    );
    assert_eq!(
        transcript
            .iter()
            .map(|turn| (turn.prompt.as_str(), turn.reply.as_str()))
            .collect::<Vec<_>>(),
        [("one", "first"), ("two", "second"), ("three", "third")]
    );
    let next = resumed
        .submit_round("continue".to_owned())
        .await
        .unwrap()
        .unwrap();
    run(&mut resumed, &next, &mut events).await;
    resumed.join().await.unwrap();
    let prompts = std::mem::take(&mut *model.prompts.lock().unwrap());
    assert_eq!(prompts.len(), 6);
    assert_eq!(prompts[1]["history"][2]["tool_result"]["call_id"], "left");
    assert_eq!(prompts[1]["history"][3]["tool_result"]["call_id"], "right");
    assert_eq!(prompts[5]["summary"], "summary");
    assert_eq!(
        prompts[5]["history"],
        serde_json::json!([
            {"user":"two"}, {"assistant":"second"}, {"user":"three"}, {"assistant":"third"}, {"user":"continue"}
        ])
    );
    (events, prompts)
}

#[tokio::test]
async fn session_loop_emits_the_same_events_and_prompts_across_backends() {
    let temp = tempfile::tempdir().unwrap();
    let [sqlite, memory] = stores(temp.path());
    let expected = conversation(sqlite, temp.path()).await;
    assert_eq!(conversation(memory, temp.path()).await, expected);
}

#[tokio::test]
async fn failed_commit_stops_the_session_and_reopens_at_last_checkpoint() {
    let temp = tempfile::tempdir().unwrap();
    let sqlite = SessionStore::new(temp.path().to_owned());
    let settings = SessionSettings::new(temp.path().to_owned());
    let memory = memory::MemoryStore::default();
    memory.fail_next_finish();
    let memory = SessionStore::with_backend(memory);
    let db = sqlite::open_database(&temp.path().join(sqlite::DATABASE_NAME)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish AFTER INSERT ON history
        WHEN json_type(NEW.payload, '$.assistant') IS NOT NULL
        BEGIN SELECT RAISE(ABORT, 'injected commit failure'); END;",
    )
    .unwrap();
    for store in [sqlite, memory] {
        let mut handle = SessionHandle::new(store.clone(), settings.clone(), |_| {
            Ok(Arc::new(ScriptedModel::default()))
        })
        .await
        .unwrap();
        let session = handle.session_id();
        let id = handle
            .submit_round("unsaved".to_owned())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(
                matches!(handle.next_event().await, Some(Event::Queued(actual)) if actual == id)
            );
            assert!(
                matches!(handle.next_event().await, Some(Event::Started(actual)) if actual == id)
            );
            assert!(matches!(handle.next_event().await, Some(Event::Finished {
                id: actual, outcome: RoundOutcome::Failed(HarnessError::SessionStorage(_))
            }) if actual == id));
            assert!(matches!(
                handle.next_event().await,
                Some(Event::SessionStopped {
                    reason: SessionFailure::Storage
                })
            ));
            assert!(handle.next_event().await.is_none());
            assert!(handle.submit_round("blocked".to_owned()).await.is_err());
            handle.join().await.unwrap();
        })
        .await
        .unwrap();
        let saved = store.load(session).await.unwrap();
        assert!(saved.history.transcript.is_empty());
        assert_eq!(
            saved.history.items,
            [
                HistoryItem::User("unsaved".to_owned()),
                HistoryItem::RoundInterrupted(RoundInterruption::Incomplete),
            ]
        );
    }
}
