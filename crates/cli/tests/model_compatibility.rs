mod support;

use std::{process::Stdio, time::Duration};

use harness_core::{SessionSettings, SessionStore};
use rusqlite::Connection;
use support::seed;
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

#[tokio::test]
async fn incompatible_model_keeps_the_current_repl_session_usable() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().to_owned());
    let mut settings = SessionSettings::new(temp.path().to_owned());
    let current = seed(&store, settings.clone(), "current question").await;
    settings.model.name = "retired-model".into();
    let target = seed(&store, settings, "target question").await;
    let db = Connection::open(temp.path().join("sessions.sqlite3")).unwrap();
    let target_record = || {
        db.query_row(
            "SELECT settings, revision FROM sessions WHERE id = ?1",
            [target.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap()
    };
    let before = target_record();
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
    let commands = format!(
        "/resume {current}\n/resume {target}\n/settings tool-mode on-demand\n/compact\n/quit\n"
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(commands.as_bytes())
        .await
        .unwrap();
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    let transcript = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{log}");
    assert!(log.contains(&format!("Resumed session {current}")), "{log}");
    assert!(
        log.contains("Resume failed: unsupported model") && log.contains("retired-model"),
        "{log}"
    );
    assert!(
        log.contains(&format!("Still in session {current}.")),
        "{log}"
    );
    assert!(!log.contains(&format!("Resumed session {target}")), "{log}");
    assert!(transcript.contains("You: current question\nAssistant: saved reply"));
    assert!(!transcript.contains("target question"));
    assert_eq!(target_record(), before);
    let (mode, completed): (String, i64) = db
        .query_row(
            "SELECT json_extract(settings, '$.tools.mode'),
                (SELECT count(*) FROM rounds WHERE session_id = ?1 AND status = 'completed')
         FROM sessions WHERE id = ?1",
            [current.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(mode, "on-demand");
    assert_eq!(
        completed, 2,
        "the original session should have run /compact"
    );
}
