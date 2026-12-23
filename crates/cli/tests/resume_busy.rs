// Exercise the private REPL command with a controllable model without changing the binary.
include!("../src/main.rs");

mod support;

use harness_core::model::{Model, ModelResponse, Prompt};
use std::time::Duration;
use tokio::{sync::Notify, time::timeout};

#[derive(Default)]
struct GatedModel {
    entered: Notify,
    release: Notify,
}

impl Model for GatedModel {
    async fn generate(&self, prompt: Prompt) -> harness_core::Result<ModelResponse> {
        if prompt.history.len() == 1 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(ModelResponse::FinalText("done".into()))
    }
}

#[tokio::test]
async fn resume_rejects_busy_session_and_succeeds_when_idle() {
    timeout(Duration::from_secs(10), async {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(temp.path().to_owned());
        let settings = SessionSettings::new(temp.path().to_owned());
        let target = support::seed(&store, settings.clone(), "target question").await;
        let model = Arc::new(GatedModel::default());
        let handle = SessionHandle::new(store.clone(), settings, |_| Ok(model.clone()))
            .await
            .unwrap();
        let current = handle.session_id();
        let first = handle.submit_round("first".into()).await.unwrap().unwrap();
        model.entered.notified().await;
        let mut slot = Some(handle);

        resume(&mut slot, Some(target), &store, false).await;
        let active = slot.as_ref().unwrap();
        assert_eq!(active.session_id(), current);
        let second = active.submit_round("queued".into()).await.unwrap().unwrap();
        // The only other session is the target of a bare /resume.
        resume(&mut slot, None, &store, false).await;
        let active = slot.as_mut().unwrap();
        assert_eq!(active.session_id(), current);
        assert!(!active.is_idle().await.unwrap());
        model.release.notify_one();
        for expected in [first, second] {
            loop {
                if let Event::Finished { id, outcome } = active.next_event().await.unwrap() {
                    assert_eq!(id, expected);
                    assert!(matches!(outcome, RoundOutcome::Completed(text) if text == "done"));
                    break;
                }
            }
        }
        assert!(active.is_idle().await.unwrap());
        resume(&mut slot, Some(target), &store, false).await;
        let resumed = slot.unwrap();
        assert_eq!(resumed.session_id(), target);
        shutdown_session(resumed).await.unwrap();
    })
    .await
    .expect("a busy /resume must return without waiting for the active round");
}
