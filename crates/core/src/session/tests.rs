use super::*;
use crate::{
    round::RoundOutcome,
    task::{SessionTask, TaskFinished},
};

struct WaitingTask;
impl SessionTask for WaitingTask {
    async fn run(self) -> crate::Result<String> {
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
