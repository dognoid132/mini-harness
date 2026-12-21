use std::{process::Stdio, sync::Arc, time::Duration};

use harness_core::{SessionHandle, SessionId, SessionSettings, SessionStore, model::DeepSeekModel};
use rusqlite::Connection;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

async fn saved_session(store: &SessionStore, settings: &SessionSettings) -> SessionId {
    let handle = SessionHandle::new(store.clone(), settings.clone(), |_| {
        DeepSeekModel::new(None).map(Arc::new)
    })
    .await
    .unwrap();
    let id = handle.session_id();
    handle.join().await.unwrap();
    id
}

#[tokio::test]
async fn repl_can_resume_another_session_after_a_storage_fault() {
    for (trigger, command, checkpoint) in [
        ("BEFORE INSERT ON rounds", "unsaved question", None),
        (
            "BEFORE UPDATE OF status ON rounds WHEN NEW.status = 'running'",
            "/compact",
            Some("queued"),
        ),
        (
            "BEFORE UPDATE OF status ON rounds WHEN NEW.status = 'completed'",
            "/compact",
            Some("running"),
        ),
        (
            "BEFORE UPDATE OF settings ON sessions",
            "/settings tool-mode on-demand",
            None,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(temp.path().to_owned());
        let settings = SessionSettings::new(temp.path().to_owned());
        let broken = saved_session(&store, &settings).await;
        let healthy = saved_session(&store, &settings).await;
        let db = Connection::open(temp.path().join("sessions.sqlite3")).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER fail_write {trigger} BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
        )).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_harness"))
            .current_dir(temp.path())
            .env("MINI_HARNESS_SESSION_DIR", temp.path())
            .env_remove("DEEPSEEK_API_KEY")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut errors = BufReader::new(child.stderr.take().unwrap()).lines();
        input
            .write_all(format!("/resume {broken}\n{command}\n").as_bytes())
            .await
            .unwrap();
        let mut log = String::new();
        timeout(Duration::from_secs(5), async {
            while let Some(line) = errors.next_line().await.unwrap() {
                log.push_str(&line);
                if line.starts_with("Session stopped:") {
                    return;
                }
            }
            panic!("REPL exited before reporting {trigger}: {log}");
        })
        .await
        .unwrap();
        assert!(log.contains("injected failure"), "{log}");
        assert!(!log.contains("Session tool mode:"));
        db.execute_batch("DROP TRIGGER fail_write").unwrap();
        input
            .write_all(format!("/resume {healthy}\n/compact\n/quit\n").as_bytes())
            .await
            .unwrap();
        drop(input);
        let result = timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(result.status.success());
        while let Some(line) = errors.next_line().await.unwrap() {
            log.push_str(&line);
        }
        assert!(log.contains(&format!("Resumed session {healthy}")), "{log}");
        assert_eq!(log.matches("Session stopped:").count(), 1);
        let output = String::from_utf8(result.stdout).unwrap();
        assert_eq!(output.matches("finished ").count(), 1, "{output}");
        let statuses = |id: SessionId| {
            db.query_row(
                "SELECT group_concat(status) FROM rounds WHERE session_id = ?1",
                [id.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap()
        };
        assert_eq!(statuses(broken).as_deref(), checkpoint);
        assert_eq!(statuses(healthy).as_deref(), Some("completed"));
    }
}
