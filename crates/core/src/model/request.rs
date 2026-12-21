use std::time::Duration;

use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{Model, ModelResponse, Prompt};
use crate::{HarnessError, Result};

/// Each request gets its own deadline. Cancellation drops the in-flight future
/// and returns no response so the supervisor can finalize the round.
pub(crate) async fn request_model(
    model: &impl Model,
    prompt: Prompt,
    request_timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<Option<ModelResponse>> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Ok(None),
        result = timeout(request_timeout, async { model.generate(prompt).await }) => {
            result.map_err(|_| HarnessError::ModelTimeout)?.map(Some)
        }
    }
}
