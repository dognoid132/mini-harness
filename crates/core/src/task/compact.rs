use super::{SessionTask, TaskContext, TaskOutput};
use crate::Result;

pub(crate) struct CompactTask;

impl SessionTask for CompactTask {
    async fn run(self, _context: TaskContext) -> Result<Option<TaskOutput>> {
        Ok(Some(TaskOutput {
            reply: "mock compact".to_owned(),
            history: Vec::new(),
        }))
    }
}
