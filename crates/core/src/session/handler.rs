use super::{Session, Submission};
use crate::{
    HarnessError,
    protocol::{ClientOp, Event},
    round::{RoundId, RoundOutcome},
    task::{CompactTask, RegularTask, TaskFinished},
};
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::{mpsc, oneshot};

enum Work {
    Ask(String),
    Compact,
}

pub(super) async fn submission_loop(session: Arc<Session>, mut rx: mpsc::Receiver<Submission>) {
    let mut pending: VecDeque<(RoundId, Work)> = VecDeque::new();
    let mut completion = None;
    let mut input_closed = false;
    loop {
        if !session.has_active_round() {
            if let Some((id, work)) = pending.pop_front() {
                let finished = match work {
                    Work::Ask(prompt) => session.spawn_task(id.clone(), RegularTask(prompt)),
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
                let (work, reply) = match submission {
                    Some(Submission::Op { op: ClientOp::Ask { prompt }, reply }) => (Work::Ask(prompt), reply),
                    Some(Submission::Op { op: ClientOp::Compact, reply }) => (Work::Compact, reply),
                    Some(Submission::Op { op: ClientOp::Cancel { round_id }, reply }) => {
                        let accepted = session.request_cancel(&round_id);
                        let _ = reply.send(None);
                        if !accepted {
                            session.emit(Event::CancelRejected(round_id)).await;
                        }
                        continue;
                    }
                    Some(Submission::IsIdle(reply)) => {
                        let _ = reply.send(pending.is_empty() && !session.has_active_round());
                        continue;
                    }
                    Some(Submission::Op { op: ClientOp::Shutdown, reply }) => {
                        rx.close();
                        let _ = reply.send(None);
                        continue;
                    }
                    None => { input_closed = true; continue; }
                };
                let id = RoundId::new();
                pending.push_back((id.clone(), work));
                let _ = reply.send(Some(id.clone()));
                session.emit(Event::Queued(id)).await;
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
