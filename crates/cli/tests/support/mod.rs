use std::sync::Arc;

use harness_core::{
    Result, SessionHandle, SessionId, SessionSettings, SessionStore,
    model::{Model, ModelResponse, Prompt},
};

// Seed completed conversations without credentials or network requests.
struct FixtureModel;

impl Model for FixtureModel {
    async fn generate(&self, _: Prompt) -> Result<ModelResponse> {
        Ok(ModelResponse::FinalText("saved reply".into()))
    }
}

pub async fn seed(store: &SessionStore, settings: SessionSettings, input: &str) -> SessionId {
    let handle = SessionHandle::new(store.clone(), settings, |_| Ok(Arc::new(FixtureModel)))
        .await
        .unwrap();
    let id = handle.session_id();
    handle.submit_round(input.to_owned()).await.unwrap();
    handle.join().await.unwrap();
    id
}
