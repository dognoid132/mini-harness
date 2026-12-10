use super::{Session, Submission};
use crate::{
    HarnessError,
    model::Model,
    protocol::{ClientOp, Event, Op},
    round::{RoundId, RoundOutcome, TurnInput},
    task::{CompactTask, RegularTask, TaskFinished},
    tools::ToolSetup,
};
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::{mpsc, oneshot};

enum Work {
    RoundInput(String),
    Compact,
}

pub(super) async fn submission_loop(
    session: Arc<Session>,
    mut rx: mpsc::Receiver<Submission>,
    model: Arc<impl Model + 'static>,
    tools: Arc<ToolSetup>,
) {
    let mut pending: VecDeque<(RoundId, Work)> = VecDeque::new();
    let mut completion = None;
    let mut input_closed = false;
    loop {
        if !session.has_active_round() {
            if let Some((id, work)) = pending.pop_front() {
                let finished = match work {
                    Work::RoundInput(prompt) => session.spawn_task(
                        id.clone(),
                        RegularTask {
                            input: TurnInput { prompt },
                            model: Arc::clone(&model),
                            tools: Arc::clone(&tools),
                        },
                    ),
                    Work::Compact => session.spawn_task(id.clone(), CompactTask),
                };
                completion = Some((id.clone(), finished));
                session.emit(Event::Started(id)).await;
            } else if input_closed {
                break;
            }
        }
        tokio::select! {
            submission = rx.recv(), if !input_closed => {
                match submission {
                    Some(Submission::Client { op: ClientOp::RoundInput { prompt }, reply }) => {
                        queue_round(&session, &mut pending, Work::RoundInput(prompt), reply).await;
                    }
                    Some(Submission::Client { op: ClientOp::Op(op), reply }) => {
                        handle_op(&session, &mut pending, &mut rx, op, reply).await;
                    }
                    Some(Submission::IsIdle(reply)) => {
                        let _ = reply.send(pending.is_empty() && !session.has_active_round());
                    }
                    None => input_closed = true,
                }
            }
            finished = wait_for_completion(&mut completion) => {
                completion = None;
                let id = finished.id.clone();
                if let Some(outcome) = session.on_task_finished(finished).await {
                    session.emit(Event::Finished { id, outcome }).await;
                }
            }
        }
    }
}

async fn queue_round(
    session: &Session,
    pending: &mut VecDeque<(RoundId, Work)>,
    work: Work,
    reply: oneshot::Sender<Option<RoundId>>,
) {
    let id = RoundId::new();
    pending.push_back((id.clone(), work));
    let _ = reply.send(Some(id.clone()));
    session.emit(Event::Queued(id)).await;
}

async fn handle_op(
    session: &Session,
    pending: &mut VecDeque<(RoundId, Work)>,
    rx: &mut mpsc::Receiver<Submission>,
    op: Op,
    reply: oneshot::Sender<Option<RoundId>>,
) {
    match op {
        Op::Compact => queue_round(session, pending, Work::Compact, reply).await,
        Op::Cancel { round_id } => {
            let accepted = session.request_cancel(&round_id);
            let _ = reply.send(None);
            if !accepted {
                session.emit(Event::CancelRejected(round_id)).await;
            }
        }
        Op::Shutdown => {
            rx.close();
            let _ = reply.send(None);
        }
    }
}

async fn wait_for_completion(
    completion: &mut Option<(RoundId, oneshot::Receiver<RoundOutcome>)>,
) -> TaskFinished {
    let Some((id, receiver)) = completion else {
        return std::future::pending().await;
    };
    let outcome = receiver.await.unwrap_or_else(|source| {
        RoundOutcome::Failed(HarnessError::SignalLost {
            operation: "the supervisor reported completion",
            source,
        })
    });
    TaskFinished {
        id: id.clone(),
        outcome,
    }
}
