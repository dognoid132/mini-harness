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
        let round = RoundContext {
            id: context.round_id.clone(),
            max_steps: context.session.settings().max_steps,
            instructions: context.session.instructions_for_next_dialogue(),
        };
        run_round(&context, &round, self.model.as_ref(), self.tools.as_ref()).await
    }
}
