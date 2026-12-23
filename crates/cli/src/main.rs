use anyhow::Context;
use clap::{Parser, Subcommand};
use harness_core::{
    Event, ExecProfile, HarnessError, Op, RoundId, RoundOutcome, SessionHandle, SessionId,
    SessionSettings, SessionStore, model::DeepSeekModel, tools::ToolMode,
};
use std::{env, future::Future, path::PathBuf, sync::Arc};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Parser)]
#[command(
    name = "harness",
    version,
    about = "Start an interactive harness session"
)]
struct Cli {
    /// Disable tools for new sessions.
    #[arg(long, conflicts_with = "allow_tool")]
    no_tools: bool,

    /// Allow this built-in tool in new sessions. Repeat to allow more tools.
    #[arg(long, value_name = "NAME")]
    allow_tool: Vec<String>,

    /// Tool declaration mode for new sessions (direct or on-demand).
    #[arg(long, default_value = "direct")]
    tool_mode: ToolMode,

    /// Shell policy for new sessions (read-only or offline build). Requires --allow-tool exec_command.
    #[arg(long, default_value = "read-only")]
    exec_profile: ExecProfile,
}

#[derive(Parser)]
#[command(name = "/", disable_help_subcommand = true)]
struct LineCommand {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Compact,
    #[command(subcommand)]
    Settings(Setting),
    Cancel {
        round_id: RoundId,
    },
    Resume {
        session_id: Option<SessionId>,
        #[arg(long, requires = "session_id")]
        enable_build: bool,
    },
    Delete {
        session_id: SessionId,
    },
    Quit,
}

#[derive(Subcommand)]
enum Setting {
    ToolMode { mode: ToolMode },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let mut settings =
        SessionSettings::new(env::current_dir().context("reading the workspace path")?);
    settings.tools.mode = cli.tool_mode;
    settings.exec.profile = cli.exec_profile;
    if cli.no_tools || !cli.allow_tool.is_empty() {
        settings.tools.allowed_tools = Some(cli.allow_tool);
    }
    let store = SessionStore::new(
        env::var_os("MINI_HARNESS_SESSION_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".mini-harness/sessions")),
    );
    // Open a session when the user first submits work or resumes a saved session.
    let mut session_handle = None;
    let repl_result = run_repl(&mut session_handle, &store, &settings).await;
    let shutdown_result = match session_handle {
        Some(active_session) => shutdown_session(active_session).await,
        None => Ok(()),
    };
    repl_result.and(shutdown_result)
}

fn session_model(settings: &SessionSettings) -> harness_core::Result<Arc<DeepSeekModel>> {
    if settings.exec.profile != settings.exec.effective_profile() {
        eprintln!(
            "Legacy build session remains read-only. To upgrade, reopen with /resume ID --enable-build."
        );
    }
    DeepSeekModel::with_settings(env::var("DEEPSEEK_API_KEY").ok(), &settings.model).map(Arc::new)
}

async fn current_or_new<'a>(
    slot: &'a mut Option<SessionHandle>,
    store: &SessionStore,
    settings: &SessionSettings,
) -> Option<&'a mut SessionHandle> {
    match slot {
        Some(session_handle) => Some(session_handle),
        None => {
            let session_handle =
                match SessionHandle::new(store.clone(), settings.clone(), session_model).await {
                    Ok(handle) => handle,
                    Err(error) => {
                        eprintln!("Cannot open a new session: {error}");
                        return None;
                    }
                };
            eprintln!("New session {}", session_handle.session_id());
            Some(slot.insert(session_handle))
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
    let request = session_handle.submit_op(Op::Shutdown);
    let shutdown = while_reading_events(&mut session_handle, request).await;
    session_handle
        .join_with_events(print_event)
        .await
        .context("joining the session worker")?;
    match shutdown {
        Ok(_) | Err(HarnessError::SessionClosed) => Ok(()),
        Err(error) => Err(error).context("stopping the session"),
    }
}

async fn retire_session(slot: &mut Option<SessionHandle>) {
    if let Some(handle) = slot.take()
        && let Err(error) = handle.join_with_events(print_event).await
    {
        eprintln!("Session worker stopped: {error}. Use /resume or start a new session.");
    }
}

async fn run_repl(
    slot: &mut Option<SessionHandle>,
    store: &SessionStore,
    settings: &SessionSettings,
) -> anyhow::Result<()> {
    eprintln!(
        "Type a question, /compact, /cancel ID, /resume [ID], /delete ID, /settings tool-mode <direct|on-demand> or /quit."
    );
    let mut lines = BufReader::new(tokio::io::stdin()).lines();

    loop {
        tokio::select! {
            read_result = lines.next_line() => {
                let Some(line) = read_result.context("reading REPL input")? else { return Ok(()) };
                let input = line.trim();
                if input.is_empty() { continue }
                let Some(command_text) = input.strip_prefix('/') else {
                    if let Some(handle) = current_or_new(slot, store, settings).await {
                        let submission = handle.submit_round(input.to_owned());
                        session_request(slot, submission).await;
                    }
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
                    Command::Settings(Setting::ToolMode { mode }) => {
                        let Some(handle) = slot.as_mut() else {
                            eprintln!("No active session; ask a question or use /resume first");
                            continue;
                        };
                        let request = handle.submit_op(Op::SetToolMode { mode });
                        if session_request(slot, request).await.is_some() {
                            eprintln!("Session tool mode: {mode}");
                        }
                    }
                    Command::Compact => {
                        if let Some(handle) = current_or_new(slot, store, settings).await {
                            let request = handle.submit_op(Op::Compact);
                            session_request(slot, request).await;
                        }
                    }
                    Command::Cancel { round_id } => match slot.as_mut() {
                        Some(handle) => {
                            let request = handle.submit_op(Op::Cancel { round_id });
                            session_request(slot, request).await;
                        }
                        None => eprintln!("No active round"),
                    },
                    Command::Resume { session_id, enable_build } => resume(slot, session_id, store, enable_build).await,
                    Command::Delete { session_id } => {
                        delete_session(store, slot.as_ref().map(SessionHandle::session_id), session_id).await;
                    }
                }
            }
            event = read_event(slot) => match event {
                Some(event @ Event::SessionStopped { .. }) => {
                    print_event(event);
                    retire_session(slot).await;
                }
                Some(event) => print_event(event),
                None => retire_session(slot).await,
            },
        }
    }
}

async fn delete_session(store: &SessionStore, current: Option<SessionId>, target: SessionId) {
    if current == Some(target) {
        eprintln!("Cannot delete the current session");
        return;
    }

    match store.delete(target).await {
        Ok(()) => eprintln!("Deleted session {target}"),
        Err(error) => eprintln!("Delete failed: {error}"),
    }
}

async fn resume(
    slot: &mut Option<SessionHandle>,
    target: Option<SessionId>,
    store: &SessionStore,
    enable_build: bool,
) {
    if let Some(session_handle) = slot.as_mut() {
        let idle = session_handle.is_idle();
        if session_request(slot, idle).await == Some(false) {
            eprintln!("Session is busy; try /resume after its rounds finish");
            return;
        }
    }
    let current = slot.as_ref().map(SessionHandle::session_id);
    let target_lookup = match (target, current) {
        (Some(id), _) => Ok(Some(id)),
        (None, _) => store.latest(current).await,
    };
    let target_id = match target_lookup {
        Ok(Some(id)) => id,
        Ok(None) => {
            eprintln!("No other saved session");
            return;
        }
        Err(error) => {
            eprintln!("Resume failed: {error}");
            return;
        }
    };
    if current == Some(target_id) {
        eprintln!("Already in session {target_id}");
        return;
    }

    let opened = if enable_build {
        SessionHandle::upgrade_legacy_build(store.clone(), target_id, session_model).await
    } else {
        SessionHandle::get(store.clone(), target_id, session_model).await
    };
    let mut new_handle = match opened {
        Ok(session_handle) => session_handle,
        Err(error) => {
            eprintln!("Resume failed: {error}");
            if let Some(id) = current {
                eprintln!("Still in session {id}.");
            }
            return;
        }
    };
    let transcript = new_handle.take_resume_transcript();
    if let Some(old_handle) = slot.replace(new_handle)
        && let Err(error) = shutdown_session(old_handle).await
    {
        eprintln!("Previous session stopped: {error:#}");
    }
    eprintln!("Resumed session {target_id}");
    for turn in transcript {
        println!("You: {}\nAssistant: {}", turn.prompt, turn.reply);
    }
}

async fn session_request<T>(
    slot: &mut Option<SessionHandle>,
    request: impl Future<Output = harness_core::Result<T>>,
) -> Option<T> {
    let handle = slot.as_mut()?;
    match while_reading_events(handle, request).await {
        Ok(reply) => Some(reply),
        Err(error) => {
            eprintln!("Session request failed: {error}");
            if handle.is_closed() {
                retire_session(slot).await;
            }
            None
        }
    }
}

// Drain the bounded event channel while waiting for a reply so the session loop can keep running.
async fn while_reading_events<T>(
    session_handle: &mut SessionHandle,
    request: impl Future<Output = harness_core::Result<T>>,
) -> harness_core::Result<T> {
    tokio::pin!(request);
    loop {
        tokio::select! {
            biased;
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
        Event::SessionStopped { reason } => {
            eprintln!(
                "Session stopped: {reason}. Queued work will not run. Use /resume or start a new session."
            );
        }
        Event::Queued(id) => println!("queued {id}"),
        Event::Started(id) => println!("started {id}"),
        Event::ToolStarted {
            id,
            step,
            call_id,
            name,
        } => {
            println!("tool started {id} step {step} {call_id} {name}");
        }
        Event::ToolFinished {
            id,
            step,
            call_id,
            outcome,
            text,
        } => {
            println!("tool finished {id} step {step} {call_id} {outcome:?}");
            let mut display = String::with_capacity(text.len());
            for character in text.chars() {
                if character.is_control() && !matches!(character, '\n' | '\t') {
                    display.extend(character.escape_default());
                } else {
                    display.push(character);
                }
            }
            println!("{display}");
        }
        Event::Finished { id, outcome } => match outcome {
            RoundOutcome::Completed(reply) => println!("finished {id} {reply}"),
            RoundOutcome::Cancelled => println!("cancelled {id}"),
            RoundOutcome::Failed(error) => eprintln!("failed {id} {error}"),
        },
        Event::CancelRejected(id) => eprintln!("No cancellable active round {id}"),
    }
}
