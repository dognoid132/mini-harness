use std::{
    io,
    sync::{Arc, Mutex},
};
use tokio::{runtime::Handle as RuntimeHandle, sync::mpsc, task::JoinHandle};

use crate::{
    protocol::{ClientOp, Event, SessionId},
    round::RunningRound,
};

mod handler;
pub(crate) mod store;

const SUBMISSION_CAPACITY: usize = 32;
const EVENT_CAPACITY: usize = 32;

pub(crate) struct Session {
    pub(crate) active_round: Mutex<Option<RunningRound>>,
    tx_event: mpsc::Sender<Event>,
}

pub(crate) struct SessionIO {
    pub(crate) tx_submission: mpsc::Sender<ClientOp>,
    pub(crate) rx_event: mpsc::Receiver<Event>,
}

pub(crate) struct SessionInit {
    pub(crate) id: SessionId,
    runtime: RuntimeHandle,
    io: SessionIO,
    rx_submission: mpsc::Receiver<ClientOp>,
    tx_event: mpsc::Sender<Event>,
}

impl Session {
    pub(crate) fn initialize(resume: Option<SessionId>) -> io::Result<SessionInit> {
        let runtime = RuntimeHandle::try_current().map_err(io::Error::other)?;
        let id = match resume {
            Some(id) => {
                store::ensure_exists(id)?;
                id
            }
            None => store::create()?,
        };
        let (tx_submission, rx_submission) = mpsc::channel(SUBMISSION_CAPACITY);
        let (tx_event, rx_event) = mpsc::channel(EVENT_CAPACITY);
        Ok(SessionInit {
            id,
            runtime,
            io: SessionIO {
                tx_submission,
                rx_event,
            },
            rx_submission,
            tx_event,
        })
    }

    pub(crate) fn start(init: SessionInit) -> (SessionIO, JoinHandle<()>) {
        let SessionInit {
            runtime,
            io,
            rx_submission,
            tx_event,
            ..
        } = init;
        let session = Arc::new(Self::new(tx_event));
        let worker = runtime.spawn(handler::submission_loop(session, rx_submission));
        (io, worker)
    }

    fn new(tx_event: mpsc::Sender<Event>) -> Self {
        Self {
            active_round: Mutex::new(None),
            tx_event,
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
