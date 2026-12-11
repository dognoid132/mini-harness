use std::{future::Future, sync::Arc};

use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    ConversationTurn, HarnessError, Result, SessionSettings,
    model::Model,
    protocol::{ClientOp, Event, Op},
    round::RoundId,
    session::{
        InitializedSession, Session, SessionId, SessionSpawnArgs, SessionStart, Submission,
        store::SessionStore,
    },
    tools::ToolSetup,
};

const SUBMISSION_CAPACITY: usize = 32;
const EVENT_CAPACITY: usize = 32;

pub struct SessionHandle {
    session_id: SessionId,
    _session: Arc<Session>,
    io: SessionIO,
    worker: JoinHandle<Result<()>>,
    resume_transcript: Vec<ConversationTurn>,
}

struct SessionIO {
    tx_submission: mpsc::Sender<Submission>,
    rx_event: mpsc::Receiver<Event>,
}

impl SessionHandle {
    pub async fn new<M: Model + 'static>(
        store: SessionStore,
        settings: SessionSettings,
        model: impl FnOnce(&SessionSettings) -> Result<Arc<M>>,
    ) -> Result<Self> {
        Self::open(store, SessionStart::New(Box::new(settings)), model).await
    }

    pub async fn get<M: Model + 'static>(
        store: SessionStore,
        id: SessionId,
        model: impl FnOnce(&SessionSettings) -> Result<Arc<M>>,
    ) -> Result<Self> {
        Self::open(store, SessionStart::Resume(id), model).await
    }

    pub fn is_idle(&self) -> impl Future<Output = Result<bool>> + use<> {
        let sender = self.io.tx_submission.clone();
        async move {
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(Submission::IsIdle(reply))
                .await
                .map_err(|_| HarnessError::SessionClosed)?;
            response.await.map_err(|source| HarnessError::SignalLost {
                operation: "the idle check was answered",
                source,
            })
        }
    }

    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub fn take_resume_transcript(&mut self) -> Vec<ConversationTurn> {
        std::mem::take(&mut self.resume_transcript)
    }

    #[cfg(test)]
    pub(crate) async fn new_with_tools<M: Model + 'static>(
        store: SessionStore,
        settings: SessionSettings,
        services: impl FnOnce(&SessionSettings) -> Result<(Arc<M>, Arc<ToolSetup>)>,
    ) -> Result<Self> {
        Self::open_with_services(store, SessionStart::New(Box::new(settings)), services).await
    }

    async fn open<M: Model + 'static>(
        store: SessionStore,
        start: SessionStart,
        model: impl FnOnce(&SessionSettings) -> Result<Arc<M>>,
    ) -> Result<Self> {
        Self::open_with_services(store, start, |settings| {
            let tools = ToolSetup::builtins(&settings.tools)?;
            Ok((model(settings)?, Arc::new(tools)))
        })
        .await
    }

    async fn open_with_services<M: Model + 'static>(
        store: SessionStore,
        start: SessionStart,
        services: impl FnOnce(&SessionSettings) -> Result<(Arc<M>, Arc<ToolSetup>)>,
    ) -> Result<Self> {
        let (tx_submission, rx_submission) = mpsc::channel(SUBMISSION_CAPACITY);
        let (tx_event, rx_event) = mpsc::channel(EVENT_CAPACITY);
        let InitializedSession {
            id: session_id,
            session,
            worker,
            transcript,
        } = Session::initialize(SessionSpawnArgs {
            services,
            store,
            start,
            rx_submission,
            tx_event,
        })
        .await?;
        Ok(Self {
            session_id,
            _session: session,
            io: SessionIO {
                tx_submission,
                rx_event,
            },
            worker,
            resume_transcript: transcript,
        })
    }

    /// Returns the queued round ID for Ask and Compact, or None for Cancel and Shutdown.
    /// The caller can keep reading events while the handler acknowledges the request.
    pub fn submit(&self, op: ClientOp) -> impl Future<Output = Result<Option<RoundId>>> + use<> {
        let sender = self.io.tx_submission.clone();
        async move {
            let (reply, receipt) = tokio::sync::oneshot::channel();
            sender
                .send(Submission::Client { op, reply })
                .await
                .map_err(|_| HarnessError::SessionClosed)?;
            receipt.await.map_err(|source| HarnessError::SignalLost {
                operation: "submission was acknowledged",
                source,
            })?
        }
    }

    pub fn submit_round(
        &self,
        prompt: String,
    ) -> impl Future<Output = Result<Option<RoundId>>> + use<> {
        self.submit(ClientOp::RoundInput { prompt })
    }

    pub fn submit_op(&self, op: Op) -> impl Future<Output = Result<Option<RoundId>>> + use<> {
        self.submit(ClientOp::Op(op))
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        self.io.rx_event.recv().await
    }

    pub async fn join(self) -> Result<()> {
        // Close both endpoints before joining so the worker can finish without a caller.
        drop(self.io);
        self.worker.await?
    }

    /// Close the submission endpoint and deliver remaining events while the worker exits.
    pub async fn join_with_events(self, mut on_event: impl FnMut(Event)) -> Result<()> {
        let SessionIO {
            tx_submission,
            mut rx_event,
        } = self.io;
        drop(tx_submission);
        let mut worker = self.worker;

        let worker_result = loop {
            tokio::select! {
                result = &mut worker => break result,
                event = rx_event.recv() => match event {
                    Some(event) => on_event(event),
                    None => break worker.await,
                },
            }
        };

        // The handle still keeps Session alive, so close the receiver after the worker exits.
        rx_event.close();
        while let Some(event) = rx_event.recv().await {
            on_event(event);
        }
        worker_result?
    }
}
