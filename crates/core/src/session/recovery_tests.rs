use super::*;
use crate::{ToolCallOutcome, model::ToolBatch, tools::ToolMode};
use serde_json::{Value, json};
use tokio::time::timeout;

struct PausableEcho(Arc<Notify>);

impl Tool for PausableEcho {
    fn definition(&self) -> ToolDefinition {
        EchoTool.definition()
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        context: &'a crate::tools::ToolExecutionContext,
    ) -> ToolFuture<'a> {
        if call.id == "active" {
            return Box::pin(async move {
                self.0.notify_one();
                std::future::pending().await
            });
        }
        EchoTool.execute(call, context)
    }
}

fn batch(ids: &[&str]) -> ModelResponse {
    ModelResponse::ToolCalls(ToolBatch {
        assistant_text: None,
        calls: ids
            .iter()
            .map(|id| ToolCall {
                arguments: json!({"text": id}).to_string(),
                ..call(id, "echo")
            })
            .collect(),
    })
}

fn snapshot(prompt: &Prompt) -> Value {
    json!({
        "step": prompt.step,
        "instructions": prompt.instructions,
        "history": prompt.history.as_slice(),
        "tools": prompt.tools,
        "summary": prompt.summary,
        "max_output_tokens": prompt.max_output_tokens,
    })
}

async fn ask(handle: &mut SessionHandle, question: &str) -> ConversationTurn {
    let id = submit(handle, question).await;
    let reply = finished(handle, &id).await;
    ConversationTurn {
        id,
        prompt: question.to_owned(),
        reply,
    }
}

async fn compact(handle: &mut SessionHandle) {
    let id = handle.submit_op(Op::Compact).await.unwrap().unwrap();
    assert_eq!(finished(handle, &id).await, "Compacted earlier dialogue.");
}

fn summary_source(prompt: &Prompt) -> Vec<HistoryItem> {
    let [HistoryItem::User(source)] = prompt.history.as_slice() else {
        panic!("expected serialized dialogues in the summary request");
    };
    source
        .lines()
        .flat_map(|line| serde_json::from_str::<Vec<HistoryItem>>(line).unwrap())
        .collect()
}

async fn cancel_batch(handle: &mut SessionHandle, entered: &Notify) {
    let id = submit(handle, "cancel this").await;
    entered.notified().await;
    handle
        .submit_op(Op::Cancel {
            round_id: id.clone(),
        })
        .await
        .unwrap();
    let mut outcomes = Vec::new();
    loop {
        match handle.next_event().await.unwrap() {
            Event::ToolFinished {
                id: actual,
                call_id,
                outcome,
                ..
            } => {
                assert_eq!(actual, id);
                outcomes.push((call_id, outcome));
            }
            Event::Finished {
                id: actual,
                outcome,
            } => {
                assert_eq!(actual, id);
                assert!(matches!(outcome, RoundOutcome::Cancelled));
                break;
            }
            Event::Queued(_) | Event::Started(_) | Event::ToolStarted { .. } => {}
            _ => panic!("unexpected cancellation event"),
        }
    }
    assert_eq!(
        outcomes,
        [
            #[cfg(unix)]
            ("find".into(), ToolCallOutcome::Succeeded),
            ("saved".into(), ToolCallOutcome::Succeeded),
            ("active".into(), ToolCallOutcome::Cancelled),
            ("pending".into(), ToolCallOutcome::NotStarted),
        ]
    );
}

fn text(s: &str) -> ModelResponse {
    ModelResponse::FinalText(s.to_owned())
}

fn before_reopen() -> Vec<ModelResponse> {
    vec![
        batch(&["left", "right"]),
        text("first answer"),
        text("second answer"),
        text("third answer"),
        text("first summary"),
        #[cfg(unix)]
        ModelResponse::ToolCalls(
            ToolCall {
                arguments: json!({"query":"apply_patch"}).to_string(),
                ..call("find", "tool_search")
            }
            .into(),
        ),
        batch(&["saved", "active", "pending"]),
    ]
}

fn follow_up_responses() -> [ModelResponse; 4] {
    [
        text("follow-up answer"),
        text("another answer"),
        text("merged summary"),
        text("done"),
    ]
}

#[derive(Clone, Copy)]
enum Backend {
    Sqlite,
    Memory,
}

async fn conversation(backend: Backend, restart: bool) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("sessions");
    let store = match backend {
        Backend::Sqlite => SessionStore::new(database.clone()),
        Backend::Memory => SessionStore::in_memory(),
    };
    let mut saved = settings(dir.path());
    saved.context.reply_tokens = 771;
    #[cfg(unix)]
    {
        saved.tools.allowed_tools = Some(vec!["echo".into(), "apply_patch".into()]);
    }
    let entered = Arc::new(Notify::new());
    let (tx, mut prompts) = mpsc::unbounded_channel();
    let mut responses = before_reopen();
    if !restart {
        responses.extend(follow_up_responses());
    }
    let mut handle = SessionHandle::new_with_tools(store.clone(), saved.clone(), |config| {
        let tools = ToolSetup::with_test_handler(config, PausableEcho(entered.clone()))?;
        let model = CaptureModel {
            model: ScriptedModel::with_responses(responses),
            prompts: tx.clone(),
        };
        Ok((Arc::new(model), Arc::new(tools)))
    })
    .await
    .unwrap();
    let session = handle.session_id();
    let mut turns = Vec::new();
    for question in ["one", "two", "three"] {
        turns.push(ask(&mut handle, question).await);
    }
    compact(&mut handle).await;
    let initial = std::iter::from_fn(|| prompts.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(
        initial.len(),
        5,
        "two samples, two replies and one summary request"
    );
    let source = summary_source(&initial[4]);
    assert!(matches!(source.as_slice(), [
        HistoryItem::User(user), HistoryItem::ToolCallBatch(batch),
        HistoryItem::ToolResult { call_id: a, text: left, is_error: false },
        HistoryItem::ToolResult { call_id: b, text: right, is_error: false },
        HistoryItem::Assistant(_)
    ] if user == "one" && batch.calls.len() == 2 && batch.calls[0].id == *a && batch.calls[1].id == *b
        && a == "left" && b == "right" && left == a && right == b));

    // Discover a deferred tool inside the cancelled round, then check that it expires.
    saved.tools.mode = ToolMode::OnDemand;
    handle
        .submit_op(Op::SetToolMode {
            mode: saved.tools.mode,
        })
        .await
        .unwrap();
    cancel_batch(&mut handle, &entered).await;
    #[cfg(unix)]
    {
        let search = prompts.try_recv().unwrap();
        assert!(!search.tools.iter().any(|tool| tool.name == "apply_patch"));
        assert!(search.tools.iter().any(|tool| tool.name == "tool_search"));
    }
    let during = prompts.try_recv().unwrap();
    #[cfg(unix)]
    assert!(during.tools.iter().any(|tool| tool.name == "apply_patch"));
    assert_eq!(during.summary.as_deref(), Some("first summary"));
    if restart {
        handle.submit_op(Op::Shutdown).await.unwrap();
        handle.join_with_events(|_| {}).await.unwrap();
        let reopened = match backend {
            Backend::Sqlite => SessionStore::new(database),
            Backend::Memory => store,
        };
        handle = SessionHandle::get(reopened, session, |settings| {
            assert_eq!(settings, &saved);
            Ok(Arc::new(CaptureModel {
                model: ScriptedModel::with_responses(follow_up_responses()),
                prompts: tx,
            }))
        })
        .await
        .unwrap();
        assert_eq!(handle.session_id(), session);
        assert_eq!(handle.take_resume_transcript(), turns);
    }

    ask(&mut handle, "follow up").await;
    let next = prompts.try_recv().unwrap();
    assert_follow_up(&next, &saved, &during);
    let (merge, after) = merge_cancelled_round(&mut handle, &mut prompts, &next).await;
    handle.join().await.unwrap();
    vec![snapshot(&next), snapshot(&merge), snapshot(&after)]
}

fn assert_follow_up(next: &Prompt, saved: &SessionSettings, during: &Prompt) {
    assert_eq!(next.instructions, saved.instructions);
    assert_eq!(next.max_output_tokens, saved.context.reply_tokens);
    assert_eq!(next.summary.as_deref(), Some("first summary"));
    assert_eq!(next.step, 1);
    assert_eq!(
        next.tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        [
            "echo",
            #[cfg(unix)]
            "tool_search",
        ]
    );
    let marker = HistoryItem::RoundInterrupted(RoundInterruption::Cancelled);
    let (before_batch, after_batch) = next.history.split_at(during.history.len());
    assert_eq!(before_batch, during.history.as_slice());
    let (recent, discovery) = before_batch.split_at(5);
    #[cfg(unix)]
    assert!(matches!(discovery, [
        HistoryItem::ToolCallBatch(batch),
        HistoryItem::ToolResult { call_id, text, is_error: false }
    ] if batch.calls.len() == 1 && batch.calls[0].id == *call_id && call_id == "find" && text.contains("apply_patch")));
    #[cfg(not(unix))]
    assert!(discovery.is_empty());
    assert_eq!(
        recent,
        &[
            HistoryItem::User("two".into()),
            HistoryItem::Assistant("second answer".into()),
            HistoryItem::User("three".into()),
            HistoryItem::Assistant("third answer".into()),
            HistoryItem::User("cancel this".into()),
        ]
    );
    assert_eq!(
        next.history.iter().filter(|item| **item == marker).count(),
        1
    );
    assert!(matches!(after_batch, [
        HistoryItem::ToolCallBatch(batch),
        HistoryItem::ToolResult { call_id: a, text, is_error: false },
        HistoryItem::ToolResult { call_id: b, is_error: true, .. },
        HistoryItem::ToolResult { call_id: c, is_error: true, .. },
        HistoryItem::RoundInterrupted(RoundInterruption::Cancelled), HistoryItem::User(question)
    ] if batch.calls.iter().map(|call| &call.id).eq([a,b,c]) && a == "saved" && text == a
        && b == "active" && c == "pending" && question == "follow up"));
}

async fn merge_cancelled_round(
    handle: &mut SessionHandle,
    prompts: &mut mpsc::UnboundedReceiver<Prompt>,
    next: &Prompt,
) -> (Prompt, Prompt) {
    // Two newer completed dialogues make the cancelled one eligible for compaction.
    ask(handle, "another").await;
    prompts.try_recv().unwrap();
    compact(handle).await;
    let merge = prompts.try_recv().unwrap();
    assert_eq!(merge.summary, next.summary);
    let history = next.history.as_slice();
    assert_eq!(summary_source(&merge), &history[..history.len() - 1]);
    ask(handle, "after merge").await;
    let after = prompts.try_recv().unwrap();
    assert_eq!(after.summary.as_deref(), Some("merged summary"));
    assert_eq!(
        after.history.as_slice(),
        &[
            HistoryItem::User("follow up".into()),
            HistoryItem::Assistant("follow-up answer".into()),
            HistoryItem::User("another".into()),
            HistoryItem::Assistant("another answer".into()),
            HistoryItem::User("after merge".into()),
        ]
    );
    (merge, after)
}

#[tokio::test]
async fn complex_history_produces_identical_prompts_across_reopen_and_backends() {
    timeout(Duration::from_secs(15), async {
        let baseline = conversation(Backend::Sqlite, false).await;
        assert_eq!(conversation(Backend::Sqlite, true).await, baseline);
        assert_eq!(conversation(Backend::Memory, false).await, baseline);
        assert_eq!(conversation(Backend::Memory, true).await, baseline);
    })
    .await
    .expect("complex recovery timed out");
}
