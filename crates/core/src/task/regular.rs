use std::sync::Arc;

use super::{SessionTask, TaskContext, TaskOutput};
use crate::{
    Result,
    model::Model,
    round::{RoundContext, TurnInput, run_round},
    tools::ToolSetup,
};

pub(crate) struct RegularTask<M> {
    pub(crate) input: TurnInput,
    pub(crate) model: Arc<M>,
    pub(crate) tools: Arc<ToolSetup>,
}

impl<M: Model + 'static> SessionTask for RegularTask<M> {
    async fn run(self, context: TaskContext) -> Result<Option<TaskOutput>> {
        let round = RoundContext {
            id: context.round_id,
            max_steps: 8,
        };
        run_round(
            &context.session,
            &round,
            self.input,
            self.model.as_ref(),
            self.tools.as_ref(),
        )
        .await
    }
}
