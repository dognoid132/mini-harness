use std::{collections::VecDeque, sync::Arc};

use tokio::sync::mpsc;

use crate::{
    protocol::{ClientOp, Event},
    task::RegularTask,
};

use super::Session;

pub(super) async fn submission_loop(session: Arc<Session>, mut rx: mpsc::Receiver<ClientOp>) {
    let mut pending = VecDeque::new();
    let (tx_finished, mut rx_finished) = mpsc::channel(1);
    let mut input_closed = false;

    loop {
        if !session.has_active_round() {
            if let Some(input) = pending.pop_front() {
                session.spawn_task(input, RegularTask, tx_finished.clone());
                session.emit(Event::TaskStarted).await;
            } else if input_closed {
                break;
            }
        }

        tokio::select! {
            op = rx.recv(), if !input_closed => match op {
                Some(ClientOp::Ask { prompt }) => {
                    pending.push_back(prompt);
                    session.emit(Event::InputReceived).await;
                }
                Some(ClientOp::Shutdown) => rx.close(),
                None => input_closed = true,
            },
            Some(finished) = rx_finished.recv() => {
                let result = session.on_task_finished(finished).await
                    .map(|()| "mock task completed".to_owned());
                session.emit(Event::TaskFinished { result }).await;
            }
        }
    }
}
