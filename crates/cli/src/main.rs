use std::{error::Error, io};

use clap::{Parser, Subcommand};
use harness_core::{ClientOp, Event, Handle, SessionId};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Subcommand, Debug)]
enum Commands {
    Ask { prompt: String },
    Delete { session_id: u64 },
}

#[derive(Debug, Parser)]
#[command(name = "mini-harness", version, about = "a mini version of AI harness")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(long, conflicts_with = "resume")]
    new: bool,

    /// Resume the latest saved session, or pass --resume=<SESSION_ID>.
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "SESSION_ID")]
    resume: Option<Option<u64>>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let Cli {
        command,
        new,
        resume,
    } = Cli::parse();
    let prompt = match command {
        Some(Commands::Delete { session_id }) => {
            if new || resume.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "delete does not accept session startup arguments",
                )
                .into());
            }
            Handle::delete(SessionId(session_id))?;
            println!("Deleted session {session_id}");
            return Ok(());
        }
        Some(Commands::Ask { prompt }) => Some(prompt),
        None => None,
    };

    let session_id = resolve_session(resume)?;
    let mut handle = match session_id {
        Some(id) => Handle::get(id)?,
        None => Handle::new()?,
    };
    let id = handle.session_id().0;
    if session_id.is_some() {
        eprintln!("Resumed session {id}");
    } else {
        eprintln!("New session {id}");
    }

    let run_result = match prompt {
        Some(prompt) => submit(&mut handle, ClientOp::Ask { prompt }).await,
        None => run_session(&mut handle).await,
    };

    let finish_result = finish_session(handle).await;
    run_result?;
    finish_result
}

async fn finish_session(mut handle: Handle) -> Result<(), Box<dyn Error>> {
    let shutdown_result = submit(&mut handle, ClientOp::Shutdown).await;
    while let Some(event) = handle.next_event().await {
        print_event(event);
    }
    handle.join().await?;
    shutdown_result?;
    Ok(())
}

async fn run_session(handle: &mut Handle) -> io::Result<()> {
    eprintln!("Type a question or /quit.");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();

    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else {
                    return Ok(());
                };
                let prompt = line.trim();
                if prompt == "/quit" {
                    return Ok(());
                }
                if !prompt.is_empty() {
                    submit(handle, ClientOp::Ask { prompt: prompt.to_owned() }).await?;
                }
            }
            event = handle.next_event() => {
                let event = event.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "session event stream closed")
                })?;
                print_event(event);
            }
        }
    }
}

async fn submit(handle: &mut Handle, op: ClientOp) -> io::Result<()> {
    let send = handle.submit(op);
    tokio::pin!(send);

    // Free event buffer space while the worker may be waiting to publish an event.
    loop {
        tokio::select! {
            result = &mut send => return result,
            event = handle.next_event() => match event {
                Some(event) => print_event(event),
                None => return send.await,
            },
        }
    }
}

// utility functions
fn resolve_session(resume: Option<Option<u64>>) -> io::Result<Option<SessionId>> {
    match resume {
        None => Ok(None),
        Some(Some(id)) => Ok(Some(SessionId(id))),
        Some(None) => load_latest_session_id()?
            .map(Some)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no saved sessions to resume")),
    }
}

fn load_latest_session_id() -> io::Result<Option<SessionId>> {
    Handle::latest_id()
}

fn print_event(event: Event) {
    match event {
        Event::InputReceived => println!("received"),
        Event::TaskStarted => println!("started"),
        Event::TaskFinished { result } => match result {
            Ok(reply) => println!("finished: {reply}"),
            Err(error) => eprintln!("failed: {error}"),
        },
    }
}
