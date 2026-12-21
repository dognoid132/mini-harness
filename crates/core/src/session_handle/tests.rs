use super::*;
use crate::{
    RoundOutcome,
    model::{ModelResponse, Prompt, ScriptedModel},
};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};

#[derive(Default)]
struct GatedModel {
    entered: Notify,
    release: Notify,
}

impl Model for GatedModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        if prompt.history.len() == 1 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        ScriptedModel::default().generate(prompt).await
    }
}

async fn paused_session(store: &SessionStore) -> (SessionHandle, Arc<GatedModel>, RoundId) {
    let model = Arc::new(GatedModel::default());
    let settings = SessionSettings::new(std::env::current_dir().unwrap());
    let handle = SessionHandle::new(store.clone(), settings, |_| Ok(model.clone()))
        .await
        .unwrap();
    let id = handle.submit_round("0".into()).await.unwrap().unwrap();
    model.entered.notified().await;
    (handle, model, id)
}

#[tokio::test]
async fn full_event_channel_backpressures_submissions_until_drained() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let store = SessionStore::in_memory();
        let (mut handle, model, first) = paused_session(&store).await;
        // The first round has emitted Queued and Started. Each additional round
        // acknowledges its durable queue entry before waiting to emit Queued.
        let mut expected = vec![first];
        for i in 1..EVENT_CAPACITY {
            expected.push(handle.submit_round(i.to_string()).await.unwrap().unwrap());
        }
        assert_eq!(handle.io.rx_event.len(), EVENT_CAPACITY);
        let sender = &handle.io.tx_submission;
        let mut replies = Vec::new();
        for _ in 0..SUBMISSION_CAPACITY {
            let (reply, receipt) = oneshot::channel();
            sender.try_send(Submission::IsIdle(reply)).unwrap();
            replies.push(receipt);
        }
        let (reply, _) = oneshot::channel();
        assert!(matches!(
            sender.try_send(Submission::IsIdle(reply)),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        assert!(matches!(
            replies[0].try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        // One slot lets the blocked Queued event through and unblocks the actor.
        assert!(matches!(handle.next_event().await, Some(Event::Queued(id)) if id == expected[0]));
        for receipt in replies {
            assert!(!receipt.await.unwrap());
        }
        assert_eq!(handle.io.tx_submission.capacity(), SUBMISSION_CAPACITY);
        assert!(matches!(handle.next_event().await, Some(Event::Started(id)) if id == expected[0]));
        for id in &expected[1..] {
            assert!(
                matches!(handle.next_event().await, Some(Event::Queued(actual)) if &actual == id)
            );
        }
        model.release.notify_one();
        let mut completed = Vec::new();
        handle
            .join_with_events(|event| match event {
                Event::Started(id) => assert_eq!(id, expected[completed.len()]),
                Event::Finished {
                    id,
                    outcome: RoundOutcome::Completed(_),
                } => completed.push(id),
                _ => panic!("unexpected event after backpressure was released"),
            })
            .await
            .unwrap();
        assert_eq!(completed, expected);
    })
    .await
    .expect("channels remained blocked after draining events");
}

#[tokio::test]
async fn shutdown_rejects_new_work_and_drains_one_hundred_accepted_rounds() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(temp.path().to_owned());
        let (mut handle, model, first) = paused_session(&store).await;
        let session = handle.session_id();
        let mut accepted = vec![first];
        let mut events = Vec::new();
        for i in 1..100 {
            let request = handle.submit_round(i.to_string());
            tokio::pin!(request);
            loop {
                tokio::select! {
                    receipt = &mut request => {
                        accepted.push(receipt.unwrap().unwrap());
                        break;
                    }
                    event = handle.next_event() => events.push(event.unwrap()),
                }
            }
        }
        // Let the shutdown request reach the actor while the first sample is still waiting.
        while events.len() < accepted.len() + 1 {
            events.push(handle.next_event().await.unwrap());
        }
        handle.submit_op(Op::Shutdown).await.unwrap();
        assert!(matches!(
            handle.submit_round("too late".into()).await,
            Err(HarnessError::SessionClosed)
        ));
        model.release.notify_one();
        handle
            .join_with_events(|event| events.push(event))
            .await
            .unwrap();

        let mut queued = Vec::new();
        let mut started = Vec::new();
        let mut finished = Vec::new();
        for event in events {
            match event {
                Event::Queued(id) => queued.push(id),
                Event::Started(id) => {
                    assert_eq!(started.len(), finished.len());
                    assert_eq!(queued[started.len()], id);
                    started.push(id);
                }
                Event::Finished {
                    id,
                    outcome: RoundOutcome::Completed(reply),
                } => {
                    assert_eq!(id, started[finished.len()]);
                    assert_eq!(reply, format!("mock reply: {}", finished.len()));
                    finished.push(id);
                }
                _ => panic!("unexpected event during normal shutdown"),
            }
        }
        assert_eq!(queued, accepted);
        assert_eq!(started, accepted);
        assert_eq!(finished, accepted);
        let mut reopened =
            SessionHandle::get(SessionStore::new(temp.path().to_owned()), session, |_| {
                Ok(Arc::new(ScriptedModel::default()))
            })
            .await
            .unwrap();
        let transcript = reopened.take_resume_transcript();
        assert_eq!(transcript.len(), accepted.len());
        for (i, turn) in transcript.iter().enumerate() {
            assert_eq!(turn.id, accepted[i]);
            assert_eq!(turn.prompt, i.to_string());
            assert_eq!(turn.reply, format!("mock reply: {i}"));
        }
        reopened.join().await.unwrap();
    })
    .await
    .expect("shutdown did not drain accepted rounds");
}

#[tokio::test]
async fn worker_panic_drains_buffered_events_even_with_a_live_sender() {
    let (sender, mut events) = mpsc::channel(1);
    let id = RoundId::new();
    sender.send(Event::Queued(id.clone())).await.unwrap();
    let mut worker = SessionWorker::Running(tokio::spawn(async {
        panic!("injected worker panic");
    }));
    tokio::time::timeout(Duration::from_secs(3), async {
        assert!(matches!(worker.next_event(&mut events).await, Some(Event::Queued(actual)) if actual == id));
        assert!(worker.next_event(&mut events).await.is_none());
        assert!(sender.is_closed());
        assert!(matches!(worker.join().await, Err(HarnessError::WorkerJoin(error)) if error.is_panic()));
    }).await.unwrap();
}
