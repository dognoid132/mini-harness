use anyhow::Context;
use clap::{Parser, Subcommand};
use harness_core::{
    Event, HarnessError, Op, RoundId, RoundOutcome, SessionHandle, SessionId,
    model::{DeepSeekModel, Model},
    tools::{EchoTool, ToolCatalog, ToolSettings, ToolSetup},
};
use std::{env, future::Future, sync::Arc};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Parser)]
#[command(
    name = "harness",
    version,
    about = "Start an interactive harness session"
)]
struct Cli {}

#[derive(Parser)]
#[command(name = "/", disable_help_subcommand = true)]
struct LineCommand {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Compact,
    Cancel { round_id: RoundId },
    Resume { session_id: Option<SessionId> },
    Delete { session_id: SessionId },
    Quit,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    Cli::parse();
    let model = Arc::new(
        DeepSeekModel::new(env::var("DEEPSEEK_API_KEY").ok())
            .context("initializing the DeepSeek adapter")?,
    );
    let mut catalog = ToolCatalog::default();
    catalog
        .register(EchoTool)
        .context("registering built-in tools")?;
    let tools = Arc::new(ToolSetup::new(
        catalog,
        ToolSettings {
            supports_tool_calls: true,
            allowed_tools: None,
        },
    ));
    // Open a session when the user first submits work or resumes a saved session.
    let mut session_handle = None;
    let repl_result = run_repl(&mut session_handle, &model, &tools).await;
    let shutdown_result = match session_handle {
        Some(active_session) => shutdown_session(active_session).await,
        None => Ok(()),
    };
    repl_result.and(shutdown_result)
}

fn current_or_new<'a>(
    slot: &'a mut Option<SessionHandle>,
    model: &Arc<impl Model + 'static>,
    tools: &Arc<ToolSetup>,
) -> anyhow::Result<&'a mut SessionHandle> {
    match slot {
        Some(session_handle) => Ok(session_handle),
        None => {
            let session_handle = SessionHandle::new(Arc::clone(model), Arc::clone(tools))
                .context("opening a new session")?;
            eprintln!("New session {}", session_handle.session_id());
            Ok(slot.insert(session_handle))
        }
    }
}

async fn read_event(slot: &mut Option<SessionHandle>) -> Option<Event> {
    match slot {
        Some(session_handle) => session_handle.next_event().await,
        None => std::future::pending().await,
    }
}

async fn shutdown_session(mut session_handle: SessionHandle) -> anyhow::Result<()> {
    let shutdown = submit_op(&mut session_handle, Op::Shutdown).await;
    session_handle
        .join_with_events(print_event)
        .await
        .context("joining the session worker")?;
    shutdown
}

async fn run_repl(
    slot: &mut Option<SessionHandle>,
    model: &Arc<impl Model + 'static>,
    tools: &Arc<ToolSetup>,
) -> anyhow::Result<()> {
    eprintln!("Type a question, /compact, /cancel ID, /resume [ID], /delete ID or /quit.");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();

    loop {
        tokio::select! {
            read_result = lines.next_line() => {
                let Some(line) = read_result.context("reading REPL input")? else { return Ok(()) };
                let input = line.trim();
                if input.is_empty() { continue }
                let Some(command_text) = input.strip_prefix('/') else {
                    let session_handle = current_or_new(slot, model, tools)?;
                    let submission = session_handle.submit_round(input.to_owned());
                    while_reading_events(session_handle, submission)
                        .await
                        .context("submitting round input")?;
                    continue;
                };
                let parsed = LineCommand::try_parse_from(
                    std::iter::once("/").chain(command_text.split_whitespace())
                );
                let command = match parsed {
                    Ok(LineCommand { command }) => command,
                    Err(error) => {
                        eprint!("{error}");
                        continue;
                    }
                };
                match command {
                    Command::Quit => return Ok(()),
                    Command::Compact => submit_op(current_or_new(slot, model, tools)?, Op::Compact).await?,
                    Command::Cancel { round_id } => match slot.as_mut() {
                        Some(session_handle) => submit_op(session_handle, Op::Cancel { round_id }).await?,
                        None => eprintln!("No active round"),
                    },
                    Command::Resume { session_id } => resume(slot, session_id, model, tools).await?,
                    Command::Delete { session_id } => {
                        delete_session(slot.as_ref().map(SessionHandle::session_id), session_id);
                    }
                }
            }
            event = read_event(slot) => {
                let event = event.ok_or(HarnessError::SessionClosed).context("reading session events")?;
                print_event(event);
            }
        }
    }
}

fn delete_session(current: Option<SessionId>, target: SessionId) {
    if current == Some(target) {
        eprintln!("Cannot delete the current session");
        return;
    }

    match SessionHandle::delete(target) {
        Ok(()) => eprintln!("Deleted session {target}"),
        Err(error) => eprintln!("Delete failed: {error}"),
    }
}

async fn resume(
    slot: &mut Option<SessionHandle>,
    target: Option<SessionId>,
    model: &Arc<impl Model + 'static>,
    tools: &Arc<ToolSetup>,
) -> anyhow::Result<()> {
    let current = slot.as_ref().map(SessionHandle::session_id);
    if let Some(session_handle) = slot.as_mut() {
        let idle = session_handle.is_idle();
        if !while_reading_events(session_handle, idle).await? {
            eprintln!("Session is busy; try /resume after its rounds finish");
            return Ok(());
        }
    }
    let target_lookup = match (target, current) {
        (Some(id), _) => Ok(Some(id)),
        (None, Some(id)) => SessionHandle::latest_except(id),
        (None, None) => SessionHandle::latest_id(),
    };
    let target_id = match target_lookup {
        Ok(Some(id)) => id,
        Ok(None) => {
            eprintln!("No other saved session");
            return Ok(());
        }
        Err(error) => {
            eprintln!("Resume failed: {error}");
            return Ok(());
        }
    };
    if current == Some(target_id) {
        eprintln!("Already in session {target_id}");
        return Ok(());
    }

    let new_handle = match SessionHandle::get(target_id, Arc::clone(model), Arc::clone(tools)) {
        Ok(session_handle) => session_handle,
        Err(error) => {
            eprintln!("Resume failed: {error}");
            return Ok(());
        }
    };
    if let Some(old_handle) = slot.replace(new_handle) {
        shutdown_session(old_handle).await?;
    }
    eprintln!("Resumed session {target_id}");
    Ok(())
}

async fn submit_op(session_handle: &mut SessionHandle, op: Op) -> anyhow::Result<()> {
    let send = session_handle.submit_op(op);
    while_reading_events(session_handle, send)
        .await
        .context("submitting a session operation")?;
    Ok(())
}

// Drain the bounded event channel while waiting for a reply so the session loop can keep running.
async fn while_reading_events<T>(
    session_handle: &mut SessionHandle,
    request: impl Future<Output = harness_core::Result<T>>,
) -> harness_core::Result<T> {
    tokio::pin!(request);
    loop {
        tokio::select! {
            result = &mut request => return result,
            event = session_handle.next_event() => match event {
                Some(event) => print_event(event),
                None => return request.await,
            },
        }
    }
}

fn print_event(event: Event) {
    match event {
        Event::Queued(id) => println!("queued {id}"),
        Event::Started(id) => println!("started {id}"),
        Event::Finished { id, outcome } => match outcome {
            RoundOutcome::Completed(reply) => println!("finished {id} {reply}"),
            RoundOutcome::Cancelled => println!("cancelled {id}"),
            RoundOutcome::Failed(error) => eprintln!("failed {id} {error}"),
        },
        Event::CancelRejected(id) => eprintln!("No cancellable active round {id}"),
    }
}
