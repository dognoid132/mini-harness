use std::sync::Arc;

use super::{SessionTask, TaskContext, TaskOutput};
use crate::{
    Result,
    model::Model,
    round::{RoundContext, run_round},
    tools::ToolSetup,
};

pub(crate) struct RegularTask<M> {
    pub(crate) model: Arc<M>,
    pub(crate) tools: Arc<ToolSetup>,
}

impl<M: Model + 'static> SessionTask for RegularTask<M> {
    async fn run(self, context: TaskContext) -> Result<Option<TaskOutput>> {
        let settings = context.session.settings();
        let round = RoundContext {
            id: context.round_id.clone(),
            max_steps: settings.max_steps,
            instructions: settings.instructions.clone(),
        };
        run_round(&context, &round, self.model.as_ref(), self.tools.as_ref()).await
    }
}
