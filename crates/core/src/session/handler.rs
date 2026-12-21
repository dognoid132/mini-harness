use super::{
    Session, Submission,
    store::{Change, RoundRequest},
};
use crate::{
    HarnessError, Result,
    model::Model,
    protocol::{ClientOp, Event, Op},
    round::{RoundId, RoundOutcome},
    task::{CompactTask, RegularTask, TaskFinished},
    tools::{ToolMode, ToolSetup},
};
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::{mpsc, oneshot};

pub(super) async fn submission_loop(
    session: Arc<Session>,
    mut rx: mpsc::Receiver<Submission>,
    model: Arc<impl Model + 'static>,
    mut tools: Arc<ToolSetup>,
) {
    let mut pending: VecDeque<(RoundId, RoundRequest)> = VecDeque::new();
    let mut completion = None;
    let mut input_closed = false;
    loop {
        if let Some(reason) = session.failure() {
            rx.close();
            if !session.has_active_round() {
                session.emit(Event::SessionStopped { reason }).await;
                break;
            }
            session.cancel_active_after_failure();
            input_closed = true;
        }
        if !session.has_active_round() {
            if let Some((id, work)) = pending.pop_front() {
                if let Err(error) = session.commit(&id, Change::Start(work.clone())).await {
                    session
                        .emit(Event::Finished {
                            id,
                            outcome: RoundOutcome::Failed(error),
                        })
                        .await;
                    continue;
                }
                session.emit(Event::Started(id.clone())).await;
                let finished = match work {
                    RoundRequest::Input(_) => session.spawn_task(
                        id.clone(),
                        RegularTask {
                            model: Arc::clone(&model),
                            tools: Arc::clone(&tools),
                        },
                    ),
                    RoundRequest::Compact => session.spawn_task(
                        id.clone(),
                        CompactTask {
                            model: Arc::clone(&model),
                            tools: Arc::clone(&tools),
                        },
                    ),
                };
                completion = Some((id.clone(), finished));
            } else if input_closed {
                break;
            }
        }
        tokio::select! {
            submission = rx.recv(), if !input_closed => {
                match submission {
                    Some(Submission::Client { op: ClientOp::RoundInput { prompt }, reply }) => {
                        queue_round(&session, &mut pending, RoundRequest::Input(prompt), reply).await;
                    }
                    Some(Submission::Client { op: ClientOp::Op(op), reply }) => {
                        handle_op(&session, &mut pending, &mut rx, &mut tools, op, reply).await;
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
    pending: &mut VecDeque<(RoundId, RoundRequest)>,
    work: RoundRequest,
    reply: oneshot::Sender<Result<Option<RoundId>>>,
) {
    let id = RoundId::new();
    match session.commit(&id, Change::Queue(work.clone())).await {
        Ok(()) => {
            pending.push_back((id.clone(), work));
            let _ = reply.send(Ok(Some(id.clone())));
            session.emit(Event::Queued(id)).await;
        }
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    }
}

async fn handle_op(
    session: &Session,
    pending: &mut VecDeque<(RoundId, RoundRequest)>,
    rx: &mut mpsc::Receiver<Submission>,
    tools: &mut Arc<ToolSetup>,
    op: Op,
    reply: oneshot::Sender<Result<Option<RoundId>>>,
) {
    match op {
        Op::Compact => queue_round(session, pending, RoundRequest::Compact, reply).await,
        Op::SetToolMode { mode } => {
            let result = if !pending.is_empty() || session.has_active_round() {
                Err(HarnessError::SessionBusy)
            } else {
                set_tool_mode(session, tools, mode).await
            };
            let _ = reply.send(result.map(|()| None));
        }
        Op::Cancel { round_id } => {
            let accepted = session.request_cancel(&round_id);
            let _ = reply.send(Ok(None));
            if !accepted {
                session.emit(Event::CancelRejected(round_id)).await;
            }
        }
        Op::Shutdown => {
            rx.close();
            let _ = reply.send(Ok(None));
        }
    }
}

async fn set_tool_mode(
    session: &Session,
    tools: &mut Arc<ToolSetup>,
    mode: ToolMode,
) -> Result<()> {
    let current = session.settings();
    if current.tools.mode == mode {
        return Ok(());
    }
    let mut settings = (*current).clone();
    settings.tools.mode = mode;
    let next_tools = Arc::new(tools.with_mode(mode));
    session.save_settings(settings).await?;
    *tools = next_tools;
    Ok(())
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
