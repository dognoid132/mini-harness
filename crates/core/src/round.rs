use crate::task::RunningTask;

/// The currently executing user conversation round.
pub(crate) struct RunningRound {
    pub(crate) task: RunningTask,
}
