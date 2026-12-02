use std::{
    fmt,
    str::FromStr,
    sync::{Arc, Mutex},
};
use tokio::{runtime::Handle as RuntimeHandle, sync::mpsc, task::JoinHandle};

use crate::{
    protocol::{ClientOp, Event},
    round::{RoundId, RunningRound},
};

mod handler;
pub(crate) mod store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(uuid::Uuid);

impl SessionId {
    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        uuid::Uuid::parse_str(value).map(Self)
    }
}

pub(crate) struct Session {
    pub(crate) active_round: Mutex<Option<RunningRound>>,
    tx_event: mpsc::Sender<Event>,
    _state: Mutex<SessionState>,
}

pub(crate) enum Submission {
    Op {
        op: ClientOp,
        reply: tokio::sync::oneshot::Sender<Option<RoundId>>,
    },
    IsIdle(tokio::sync::oneshot::Sender<bool>),
}

#[derive(Default)]
pub(crate) struct SessionState {}

pub(crate) enum SessionStart {
    New,
    Resume(SessionId),
}

pub(crate) struct SessionSpawnArgs {
    pub(crate) start: SessionStart,
    pub(crate) rx_submission: mpsc::Receiver<Submission>,
    pub(crate) tx_event: mpsc::Sender<Event>,
}

impl Session {
    pub(crate) fn initialize(
        args: SessionSpawnArgs,
    ) -> crate::Result<(SessionId, Arc<Self>, JoinHandle<()>)> {
        let runtime = RuntimeHandle::try_current()?;
        let SessionSpawnArgs {
            start,
            rx_submission,
            tx_event,
        } = args;
        let (id, state) = match start {
            SessionStart::New => (store::create()?, SessionState::default()),
            SessionStart::Resume(id) => (id, store::load_state(id)?),
        };
        let session = Arc::new(Self::new(state, tx_event));
        let worker = runtime.spawn(handler::submission_loop(
            Arc::clone(&session),
            rx_submission,
        ));
        Ok((id, session, worker))
    }

    fn new(state: SessionState, tx_event: mpsc::Sender<Event>) -> Self {
        Self {
            active_round: Mutex::new(None),
            tx_event,
            _state: Mutex::new(state),
        }
    }

    fn has_active_round(&self) -> bool {
        self.active_round
            .lock()
            .expect("active round mutex poisoned")
            .is_some()
    }

    async fn emit(&self, event: Event) {
        let _ = self.tx_event.send(event).await;
    }
}

#[cfg(test)]
mod tests;
