mod support;

use std::{fs, path::Path, process::Stdio, sync::Arc, time::Duration};

use harness_core::{SessionHandle, SessionId, SessionSettings, SessionStore, model::DeepSeekModel};
use rusqlite::{Connection, OptionalExtension, params};
use support::seed;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

#[derive(Clone, Copy, Debug)]
enum Fault {
    MissingSession,
    MissingWorkspace,
    WorkspaceIsFile,
    BrokenSettings,
    UnknownExecProfile,
    BrokenHistory,
    UnknownTool,
    Locked,
}

// Include the raw strings even when the injected fault makes them invalid JSON.
fn snapshot(db: &Connection, id: SessionId) -> Option<String> {
    db.query_row(
        "SELECT json_array(settings, revision,
            (SELECT json_group_array(json_array(sequence, id, request, status, error, input_rejected)
                ORDER BY sequence) FROM rounds WHERE session_id = ?1),
            (SELECT json_group_array(json_array(sequence, round_id, payload)
                ORDER BY sequence) FROM history WHERE session_id = ?1))
         FROM sessions WHERE id = ?1",
        [id.to_string()],
        |row| row.get(0),
    ).optional().unwrap()
}

async fn inject(
    fault: Fault,
    store: &SessionStore,
    db: &Connection,
    target: SessionId,
    workspace: &Path,
) -> (String, Option<SessionHandle>) {
    let id = target.to_string();
    // Restoring the target must leave the current session's updates intact.
    for (table, key) in [
        ("sessions", "id"),
        ("rounds", "session_id"),
        ("history", "session_id"),
    ] {
        db.execute(
            &format!("CREATE TEMP TABLE saved_{table} AS SELECT * FROM {table} WHERE {key} = ?1"),
            [&id],
        )
        .unwrap();
    }
    let mut owner = None;
    let expected = match fault {
        Fault::MissingSession => {
            store.delete(target).await.unwrap();
            format!("session {id} was not found")
        }
        Fault::MissingWorkspace | Fault::WorkspaceIsFile => {
            fs::remove_dir(workspace).unwrap();
            let reason = if matches!(fault, Fault::WorkspaceIsFile) {
                fs::write(workspace, "not a directory").unwrap();
                std::io::Error::from(std::io::ErrorKind::NotADirectory)
            } else {
                fs::metadata(workspace).unwrap_err()
            };
            format!(
                "cannot open session workspace {}: {reason}",
                workspace.display()
            )
        }
        Fault::BrokenSettings => {
            db.execute("UPDATE sessions SET settings = '{' WHERE id = ?1", [&id])
                .unwrap();
            "invalid session data:".into()
        }
        Fault::UnknownExecProfile => {
            db.execute(
                "UPDATE sessions SET settings = json_set(settings, '$.exec.profile', 'unknown') WHERE id = ?1",
                [&id],
            ).unwrap();
            "invalid session data:".into()
        }
        Fault::UnknownTool => {
            db.execute(
                "UPDATE sessions SET settings = json_set(settings, '$.tools.allowed_tools',
                json_array('retired_tool')) WHERE id = ?1",
                [&id],
            )
            .unwrap();
            "unknown tool in session settings: retired_tool".into()
        }
        Fault::BrokenHistory => {
            assert_eq!(
                db.execute(
                    "UPDATE history SET payload = '{' WHERE session_id = ?1
                AND json_type(payload, '$.assistant') IS NOT NULL",
                    [&id]
                )
                .unwrap(),
                1
            );
            "invalid session data:".into()
        }
        Fault::Locked => {
            owner = Some(
                SessionHandle::get(store.clone(), target, |saved| {
                    DeepSeekModel::with_settings(None, &saved.model).map(Arc::new)
                })
                .await
                .unwrap(),
            );
            format!("session {id} is already open")
        }
    };
    (expected, owner)
}

async fn repair(fault: Fault, db: &Connection, workspace: &Path, owner: Option<SessionHandle>) {
    match fault {
        Fault::MissingSession => db
            .execute_batch(
                "INSERT INTO sessions SELECT * FROM saved_sessions;
             INSERT INTO rounds SELECT * FROM saved_rounds;
             INSERT INTO history SELECT * FROM saved_history;",
            )
            .unwrap(),
        Fault::MissingWorkspace => fs::create_dir(workspace).unwrap(),
        Fault::WorkspaceIsFile => {
            fs::remove_file(workspace).unwrap();
            fs::create_dir(workspace).unwrap();
        }
        Fault::BrokenSettings | Fault::UnknownExecProfile | Fault::UnknownTool => {
            db.execute_batch(
                "UPDATE sessions SET settings = saved.settings
                FROM saved_sessions AS saved WHERE sessions.id = saved.id",
            )
            .unwrap();
        }
        Fault::BrokenHistory => {
            db.execute_batch(
                "UPDATE history SET payload = saved.payload
                FROM saved_history AS saved WHERE history.sequence = saved.sequence",
            )
            .unwrap();
        }
        Fault::Locked => owner.unwrap().join().await.unwrap(),
    }
}

async fn check_isolation(fault: Fault) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let store = SessionStore::new(root.to_owned());
    let workspace = root.join("target");
    fs::create_dir(&workspace).unwrap();
    let current = seed(
        &store,
        SessionSettings::new(root.to_owned()),
        "current question",
    )
    .await;
    let target = seed(
        &store,
        SessionSettings::new(workspace.clone()),
        "target question",
    )
    .await;
    let db = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let original = snapshot(&db, target).unwrap();
    let (expected, owner) = inject(fault, &store, &db, target, &workspace).await;
    let broken = snapshot(&db, target);
    let mut child = Command::new(env!("CARGO_BIN_EXE_harness"))
        .current_dir(root)
        .env("MINI_HARNESS_SESSION_DIR", root)
        .env_remove("DEEPSEEK_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let commands =
        format!("/resume {current}\n/resume {target}\n/settings tool-mode on-demand\n/compact\n");
    stdin.write_all(commands.as_bytes()).await.unwrap();

    // Keep the REPL alive until the original session commits a new round.
    let mut log = Vec::new();
    while let Some(line) = stderr.next_line().await.unwrap() {
        let done = line == "Session tool mode: on-demand"
            || line.starts_with("Session stopped:")
            || line.starts_with("No active session")
            || line.starts_with("Session request failed:");
        log.push(line);
        if done {
            break;
        }
    }
    assert!(
        log.contains(&format!("Resumed session {current}")),
        "{log:?}"
    );
    let failure = format!("Resume failed: {expected}");
    assert!(log.iter().any(|line| line.starts_with(&failure)), "{log:?}");
    assert_eq!(
        log.last().map(String::as_str),
        Some("Session tool mode: on-demand"),
        "{log:?}"
    );
    assert!(
        log.contains(&format!("Still in session {current}.")),
        "{log:?}"
    );
    assert!(
        !log.contains(&format!("Resumed session {target}")),
        "{log:?}"
    );
    let mut output = Vec::new();
    let round = loop {
        let line = stdout
            .next_line()
            .await
            .unwrap()
            .expect("REPL exited before /compact");
        if let Some(rest) = line.strip_prefix("finished ") {
            break rest.split_whitespace().next().unwrap().to_owned();
        }
        output.push(line);
    };
    assert_eq!(
        output,
        [
            "You: current question".to_owned(),
            "Assistant: saved reply".to_owned(),
            format!("queued {round}"),
            format!("started {round}"),
        ]
    );
    let mode: String = db
        .query_row(
            "SELECT json_extract(s.settings, '$.tools.mode') FROM sessions s
         JOIN rounds r ON r.session_id = s.id
         WHERE s.id = ?1 AND r.id = ?2 AND r.status = 'completed'",
            params![current.to_string(), round],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mode, "on-demand");
    assert_eq!(snapshot(&db, target), broken);

    repair(fault, &db, &workspace, owner).await;
    assert_eq!(snapshot(&db, target).as_deref(), Some(original.as_str()));
    stdin
        .write_all(format!("/resume {target}\n/quit\n").as_bytes())
        .await
        .unwrap();
    drop(stdin);
    assert!(child.wait().await.unwrap().success());
    let mut remaining = Vec::new();
    while let Some(line) = stderr.next_line().await.unwrap() {
        remaining.push(line);
    }
    assert_eq!(remaining, [format!("Resumed session {target}")]);
    assert_eq!(
        stdout.next_line().await.unwrap().as_deref(),
        Some("You: target question")
    );
    assert_eq!(
        stdout.next_line().await.unwrap().as_deref(),
        Some("Assistant: saved reply")
    );
    assert!(stdout.next_line().await.unwrap().is_none());
    assert_eq!(snapshot(&db, target), Some(original));
    assert_eq!(
        db.query_row("SELECT count(*) FROM sessions", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

async fn verify(fault: Fault) {
    timeout(Duration::from_secs(10), check_isolation(fault))
        .await
        .unwrap_or_else(|_| panic!("REPL stalled during {fault:?}"));
}

#[tokio::test]
async fn missing_session() {
    verify(Fault::MissingSession).await;
}

#[tokio::test]
async fn missing_workspace() {
    verify(Fault::MissingWorkspace).await;
}

#[tokio::test]
async fn workspace_is_a_file() {
    verify(Fault::WorkspaceIsFile).await;
}

#[tokio::test]
async fn malformed_settings() {
    verify(Fault::BrokenSettings).await;
}

#[tokio::test]
async fn unknown_exec_profile() {
    verify(Fault::UnknownExecProfile).await;
}

#[tokio::test]
async fn malformed_history() {
    verify(Fault::BrokenHistory).await;
}

#[tokio::test]
async fn unavailable_tool() {
    verify(Fault::UnknownTool).await;
}

#[tokio::test]
async fn another_writer_holds_the_session() {
    verify(Fault::Locked).await;
}
