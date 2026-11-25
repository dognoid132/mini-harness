use super::{SessionTask, TaskError, TaskType};

pub(crate) struct RegularTask;

impl SessionTask for RegularTask {
    fn kind(&self) -> TaskType {
        TaskType::Regular
    }

    async fn run(self, _userinput: String) -> Result<(), TaskError> {
        Ok(())
    }
}
