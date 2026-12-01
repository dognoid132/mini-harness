use std::{future::Future, io};

use tokio::task::JoinHandle;

use crate::{
    protocol::{ClientOp, Event, SessionId},
    session::{Session, SessionIO, store},
};

pub struct Handle {
    session_id: SessionId,
    io: SessionIO,
    worker: JoinHandle<()>,
}

impl Handle {
    pub fn new() -> io::Result<Self> {
        Self::open(None)
    }

    pub fn get(id: SessionId) -> io::Result<Self> {
        Self::open(Some(id))
    }

    pub fn latest_id() -> io::Result<Option<SessionId>> {
        store::latest_id()
    }

    pub fn delete(id: SessionId) -> io::Result<()> {
        store::delete(id)
    }

    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    fn open(resume: Option<SessionId>) -> io::Result<Self> {
        let init = Session::initialize(resume)?;
        let session_id = init.id;
        let (io, worker) = Session::start(init);
        Ok(Self {
            session_id,
            io,
            worker,
        })
    }

    /// The send future owns a sender so the caller can read events while waiting.
    pub fn submit(&self, op: ClientOp) -> impl Future<Output = io::Result<()>> + use<> {
        let sender = self.io.tx_submission.clone();
        async move {
            sender
                .send(op)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "session is closed"))
        }
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        self.io.rx_event.recv().await
    }

    pub async fn join(self) -> Result<(), tokio::task::JoinError> {
        drop(self.io);
        self.worker.await
    }
}
