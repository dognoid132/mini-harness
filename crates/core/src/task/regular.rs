use super::SessionTask;
use crate::Result;

pub(crate) struct RegularTask(pub(crate) String);

impl SessionTask for RegularTask {
    async fn run(self) -> Result<String> {
        Ok(format!("mock reply: {}", self.0))
    }
}
