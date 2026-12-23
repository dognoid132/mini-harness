use std::{
    io,
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};
use tokio_util::sync::CancellationToken;

use super::ExecOutput;
use crate::sandbox::CommandTag;
use crate::{HarnessError, Result, tools::ToolExecutionContext};

const OUTPUT_BYTES_PER_STREAM: usize = 8 * 1024;

pub(super) async fn execute(
    mut command: Command,
    tag: Option<CommandTag>,
    context: &ToolExecutionContext,
) -> Result<ExecOutput> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let cancellation = context.cancellation().clone();
    let (report, result) = tokio::sync::oneshot::channel();
    let (closed, wait_closed) = tokio::sync::oneshot::channel();
    context.register_cleanup(async move {
        wait_closed
            .await
            .map_err(|_| HarnessError::ToolCleanup("command owner stopped".to_owned()))?
    })?;
    tokio::spawn(async move {
        let outcome = run_command(command, cancellation, tag).await;
        let cleanup = match &outcome {
            Err(HarnessError::ToolCleanup(message)) => {
                Err(HarnessError::ToolCleanup(message.clone()))
            }
            _ => Ok(()),
        };
        let _ = report.send(outcome);
        let _ = closed.send(cleanup);
    });
    result
        .await
        .map_err(|_| HarnessError::ToolCleanup("command owner stopped".to_owned()))?
}

async fn run_command(
    mut command: Command,
    cancellation: CancellationToken,
    tag: Option<CommandTag>,
) -> Result<ExecOutput> {
    if cancellation.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "command cancelled before launch",
        )
        .into());
    }
    let mut child = command.spawn()?;
    let pid = child.id().expect("new child has a pid") as libc::pid_t;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let output = async { tokio::try_join!(capture(stdout), capture(stderr)) };
    let status = close_process_group(&mut child, pid, cancellation, tag);
    tokio::pin!(output, status);
    let (status, output) = tokio::select! {
        status = &mut status => {
            let status = status?;
            let output = tokio::time::timeout(Duration::from_secs(1), output)
                .await
                .map_err(|_| HarnessError::ToolCleanup("command output pipes remained open".to_owned()))??;
            (status, output)
        }
        output = &mut output => (status.await?, output?),
    };
    let ((stdout, stdout_truncated), (stderr, stderr_truncated)) = output;
    Ok(ExecOutput {
        exit_code: status.code(),
        signal: status.signal(),
        stdout,
        stderr,
        truncated: stdout_truncated || stderr_truncated,
    })
}

async fn close_process_group(
    child: &mut Child,
    pid: libc::pid_t,
    cancellation: CancellationToken,
    tag: Option<CommandTag>,
) -> Result<ExitStatus> {
    let leader_exited = tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        result = observe_exit(pid) => result
            .map(|()| true)
            .map_err(|error| HarnessError::ToolCleanup(format!("observing command: {error}")))?,
    };
    // Keep the leader unreaped until group shutdown, so this PID cannot be reused.
    // Darwin can reject signaling a group that consists only of a zombie leader.
    let group = stop_group(pid, leader_exited).await;
    let detached = if let Some(tag) = tag {
        tokio::task::spawn_blocking(move || tag.reap_detached(pid))
            .await
            .map_err(|e| HarnessError::ToolCleanup(e.to_string()))
            .and_then(|result| {
                result.map_err(|e| {
                    HarnessError::ToolCleanup(format!("checking detached descendants: {e}"))
                })
            })
    } else {
        Ok(())
    };
    // Attempt every cleanup even when one of the earlier steps failed.
    let status = tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .map_err(|_| {
            HarnessError::ToolCleanup("command did not exit after termination".to_owned())
        })?
        .map_err(|error| HarnessError::ToolCleanup(format!("reaping command: {error}")))?;
    group?;
    detached?;
    Ok(status)
}

async fn stop_group(pid: libc::pid_t, leader_exited: bool) -> Result<()> {
    if !leader_exited || group_has_descendants(pid)? {
        // SAFETY: pid is a positive PID returned when spawning this process group leader.
        let signal = unsafe { libc::kill(-pid, libc::SIGKILL) };
        if signal == -1 {
            let error = io::Error::last_os_error();
            if !(error.raw_os_error() == Some(libc::ESRCH)
                || (leader_exited && error.raw_os_error() == Some(libc::EPERM)))
                || group_has_descendants(pid)?
            {
                return Err(HarnessError::ToolCleanup(format!(
                    "terminating command group: {error}"
                )));
            }
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while group_has_descendants(pid)? {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, HarnessError>(())
        })
        .await
        .map_err(|_| HarnessError::ToolCleanup("command descendants did not exit".to_owned()))??;
    }
    Ok(())
}

fn group_has_descendants(pid: libc::pid_t) -> Result<bool> {
    // One slot for the leader and one for any other member. No leader means any listed
    // member is a descendant. The buffer length passed to libproc is in bytes.
    let mut members = [0 as libc::pid_t; 2];
    // SAFETY: the buffer is writable for exactly the given size.
    let count = unsafe {
        libc::proc_listpgrppids(
            pid,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as libc::c_int,
        )
    };
    if count < 0 {
        return Err(HarnessError::ToolCleanup(format!(
            "checking command group: {}",
            io::Error::last_os_error()
        )));
    }
    let count = (count as usize).min(members.len());
    Ok(members[..count]
        .iter()
        .any(|member| *member > 0 && *member != pid))
}

async fn observe_exit(pid: libc::pid_t) -> io::Result<()> {
    loop {
        let (result, observed) = {
            // SAFETY: waitid receives a valid output pointer to zero-initialized storage.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                )
            };
            (result, info.si_pid)
        };
        if result == 0 && observed == pid {
            return Ok(());
        }
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn capture(mut reader: impl AsyncRead + Unpin) -> io::Result<(String, bool)> {
    let mut buffer = [0; 4096];
    let mut kept = Vec::new();
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok((String::from_utf8_lossy(&kept).into_owned(), truncated));
        }
        let retain = count.min(OUTPUT_BYTES_PER_STREAM - kept.len());
        kept.extend_from_slice(&buffer[..retain]);
        truncated |= retain < count;
    }
}
