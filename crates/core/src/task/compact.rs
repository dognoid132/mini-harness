use super::SessionTask;
use crate::Result;

pub(crate) struct CompactTask;

impl SessionTask for CompactTask {
    async fn run(self) -> Result<String> {
        Ok("mock compact".to_owned())
    }
}
