use std::io;

use super::{SessionTask, TaskType};

pub(crate) struct RegularTask;

impl SessionTask for RegularTask {
    fn kind(&self) -> TaskType {
        TaskType::Regular
    }

    async fn run(self, _input: String) -> io::Result<()> {
        Ok(())
    }
}
