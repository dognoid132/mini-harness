use super::*;
use crate::{
    model::ScriptedModel,
    round::RoundOutcome,
    task::{SessionTask, TaskContext, TaskFinished, TaskOutput},
    tools::{ToolCatalog, ToolSettings, ToolSetup},
};

struct WaitingTask;
impl SessionTask for WaitingTask {
    async fn run(self, _context: TaskContext) -> crate::Result<Option<TaskOutput>> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancellation_and_late_completion_only_affect_their_own_round() {
    let (events, _rx) = mpsc::channel(1);
    let session = Arc::new(Session::new(SessionState::default(), events));
    let first = RoundId::new();
    let second = RoundId::new();
    for id in [first.clone(), second.clone()] {
        let finished = session.spawn_task(id.clone(), WaitingTask);
        if id == second {
            assert!(!session.request_cancel(&first));
            let stale = TaskFinished {
                id: first.clone(),
                outcome: RoundOutcome::Cancelled,
            };
            assert!(session.on_task_finished(stale).await.is_none());
        }
        assert!(session.request_cancel(&id));
        assert!(!session.request_cancel(&id));
        let notice = TaskFinished {
            id: id.clone(),
            outcome: finished.await.unwrap(),
        };
        assert_eq!(notice.id, id);
        assert!(matches!(
            session.on_task_finished(notice).await,
            Some(RoundOutcome::Cancelled)
        ));
        assert!(!session.has_active_round());
    }
}

#[tokio::test]
async fn round_input_and_compact_run_in_order_and_only_round_input_writes_history() {
    use crate::Op;
    use tokio::sync::oneshot;

    let (events, mut rx_event) = mpsc::channel(16);
    let session = Arc::new(Session::new(SessionState::default(), events));
    let (tx, rx) = mpsc::channel(4);
    let worker = tokio::spawn(handler::submission_loop(
        Arc::clone(&session),
        rx,
        Arc::new(ScriptedModel::default()),
        Arc::new(ToolSetup::new(
            ToolCatalog::default(),
            ToolSettings {
                supports_tool_calls: false,
                allowed_tools: None,
            },
        )),
    ));

    let mut receipts = Vec::new();
    for op in [
        ClientOp::RoundInput {
            prompt: "first".to_owned(),
        },
        ClientOp::Op(Op::Compact),
        ClientOp::RoundInput {
            prompt: "second".to_owned(),
        },
        ClientOp::Op(Op::Shutdown),
    ] {
        let (reply, receipt) = oneshot::channel();
        assert!(tx.send(Submission::Client { op, reply }).await.is_ok());
        receipts.push(receipt);
    }

    let mut round_ids = Vec::new();
    for receipt in receipts {
        round_ids.extend(receipt.await.unwrap());
    }
    assert_eq!(round_ids.len(), 3);
    worker.await.unwrap();

    let mut completed = Vec::new();
    while let Ok(event) = rx_event.try_recv() {
        if let Event::Finished {
            id,
            outcome: RoundOutcome::Completed(_),
        } = event
        {
            completed.push(id);
        }
    }
    assert_eq!(completed, round_ids);
    let history = session.state.lock().unwrap().history.snapshot();
    assert_eq!(
        history.as_slice(),
        [
            HistoryItem::User("first".to_owned()),
            HistoryItem::Assistant("mock reply: first".to_owned()),
            HistoryItem::User("second".to_owned()),
            HistoryItem::Assistant("mock reply: second".to_owned()),
        ],
    );
}
