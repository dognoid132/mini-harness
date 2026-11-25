use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct Session {
    pub(crate) session_state: Mutex<SessionState>,
}

#[derive(Default)]
pub(crate) struct SessionState {
    pub(crate) task_running: bool,
}

impl Session {
    pub(crate) async fn new() -> Self {
        Self::default()
    }
}
