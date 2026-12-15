use super::*;
use crate::{
    model::ScriptedModel,
    round::RoundOutcome,
    task::{SessionTask, TaskContext, TaskFinished, TaskOutput},
    tools::{ToolRegistry, ToolSettings, ToolSetup},
};

pub(super) fn test_session(events: mpsc::Sender<Event>) -> Arc<Session> {
    let mut connection = rusqlite::Connection::open_in_memory().unwrap();
    store::initialize_schema(&mut connection).unwrap();
    let stored = store::create_session(
        connection,
        SessionId::new(),
        SessionSettings::new(std::env::current_dir().unwrap()),
    )
    .unwrap();
    Session::new(stored, events).0
}

pub(super) async fn start_record(session: &Session, id: &RoundId, request: store::RoundRequest) {
    session
        .commit(id, Change::Queue(request.clone()))
        .await
        .unwrap();
    session.commit(id, Change::Start(request)).await.unwrap();
}

struct WaitingTask;
impl SessionTask for WaitingTask {
    async fn run(self, _context: TaskContext) -> crate::Result<Option<TaskOutput>> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancellation_and_late_completion_only_affect_their_own_round() {
    let (events, _rx) = mpsc::channel(1);
    let session = test_session(events);
    let first = RoundId::new();
    let second = RoundId::new();
    for id in [first.clone(), second.clone()] {
        start_record(&session, &id, store::RoundRequest::Compact).await;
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
    let session = test_session(events);
    let (tx, rx) = mpsc::channel(4);
    let worker = tokio::spawn(handler::submission_loop(
        Arc::clone(&session),
        rx,
        Arc::new(ScriptedModel::default()),
        Arc::new(ToolSetup::new(
            ToolRegistry::default(),
            ToolSettings {
                supports_tool_calls: false,
                mode: Default::default(),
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
        round_ids.extend(receipt.await.unwrap().unwrap());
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
    let history = session.history_snapshot();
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

#[tokio::test]
async fn forced_task_abort_keeps_cleanup_owned_by_the_supervisor() {
    struct DropSignal(Option<oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(dropped) = self.0.take() {
                let _ = dropped.send(());
            }
        }
    }

    struct UncooperativeTask {
        running: oneshot::Sender<()>,
        dropped: oneshot::Sender<()>,
        cleanup_started: oneshot::Sender<()>,
        release_cleanup: oneshot::Receiver<()>,
    }

    impl SessionTask for UncooperativeTask {
        async fn run(self, context: TaskContext) -> Result<Option<TaskOutput>> {
            let _signal = DropSignal(Some(self.dropped));
            let tool = context.tool_scope.start(context.cancellation.clone());
            tool.register_cleanup(async move {
                self.cleanup_started.send(()).unwrap();
                self.release_cleanup.await.unwrap();
                Ok(())
            })?;
            self.running.send(()).unwrap();
            std::future::pending().await
        }
    }

    let (events, _rx) = mpsc::channel(1);
    let session = test_session(events);
    let id = RoundId::new();
    start_record(&session, &id, store::RoundRequest::Compact).await;

    let (running, started) = oneshot::channel();
    let (dropped, aborted) = oneshot::channel();
    let (cleanup_started, cleaning) = oneshot::channel();
    let (release, release_cleanup) = oneshot::channel();
    let mut finished = session.spawn_task(
        id.clone(),
        UncooperativeTask {
            running,
            dropped,
            cleanup_started,
            release_cleanup,
        },
    );
    started.await.unwrap();
    assert!(session.request_cancel(&id));
    tokio::time::timeout(std::time::Duration::from_secs(2), aborted)
        .await
        .unwrap()
        .unwrap();
    cleaning.await.unwrap();
    assert!(session.has_active_round());
    assert!(matches!(
        finished.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    release.send(()).unwrap();
    let outcome = finished.await.unwrap();
    assert!(matches!(outcome, RoundOutcome::Cancelled));
    session
        .on_task_finished(TaskFinished { id, outcome })
        .await
        .unwrap();
    assert!(!session.has_active_round());
}
