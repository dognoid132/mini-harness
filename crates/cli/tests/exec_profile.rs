use std::{path::Path, process::Stdio, time::Duration};

use rusqlite::Connection;
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

async fn repl(dir: &Path, profile: &str, input: &[u8]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_harness"))
        .args(["--exec-profile", profile])
        .current_dir(dir)
        .env("MINI_HARNESS_SESSION_DIR", dir)
        .env_remove("DEEPSEEK_API_KEY")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).await.unwrap();
    let output = timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    log
}

#[tokio::test]
async fn profile_is_saved_without_enabling_exec_and_resume_ignores_startup_profile() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let created = repl(dir, "build", b"/compact\n/quit\n").await;
    assert!(created.contains("New session "), "{created}");
    let resumed = repl(
        dir,
        "read-only",
        b"/resume\n/settings tool-mode on-demand\n/quit\n",
    )
    .await;
    assert!(resumed.contains("Resumed session "), "{resumed}");
    assert!(!resumed.contains("Legacy build"), "{resumed}");

    let db = Connection::open(dir.join("sessions.sqlite3")).unwrap();
    let (profile, allowed): (String, Option<String>) = db.query_row(
        "SELECT json_extract(settings, '$.exec.profile'), json_extract(settings, '$.tools.allowed_tools') FROM sessions",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(profile, "build");
    assert_eq!(allowed, None);
}

#[tokio::test]
async fn legacy_build_needs_an_explicit_id_and_upgrade_to_gain_new_permissions() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    repl(dir, "build", b"/compact\n/quit\n").await;
    let db = Connection::open(dir.join("sessions.sqlite3")).unwrap();
    db.execute(
        "UPDATE sessions SET settings = json_remove(settings, '$.exec.policy_version')",
        [],
    )
    .unwrap();
    let id: String = db
        .query_row("SELECT id FROM sessions", [], |r| r.get(0))
        .unwrap();
    let legacy = repl(
        dir,
        "build",
        b"/resume --enable-build\n/resume\n/settings tool-mode on-demand\n/quit\n",
    )
    .await;
    assert!(
        legacy.contains("Legacy build session remains read-only"),
        "{legacy}"
    );
    let version = || {
        db.query_row(
            "SELECT json_extract(settings, '$.exec.policy_version') FROM sessions",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(version(), "legacy");
    let upgraded = repl(
        dir,
        "read-only",
        format!("/resume {id} --enable-build\n/quit\n").as_bytes(),
    )
    .await;
    assert!(upgraded.contains("Resumed session"), "{upgraded}");
    assert_eq!(version(), "build-v1");
    let next = repl(dir, "read-only", b"/resume\n/quit\n").await;
    assert!(
        next.contains("Resumed session") && !next.contains("Legacy build"),
        "{next}"
    );
}

#[tokio::test]
async fn failed_upgrade_leaves_the_current_session_usable_and_old_policy_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    repl(dir, "build", b"/compact\n/quit\n").await;
    let db = Connection::open(dir.join("sessions.sqlite3")).unwrap();
    db.execute(
        "UPDATE sessions SET settings = json_remove(settings, '$.exec.policy_version')",
        [],
    )
    .unwrap();
    let old: String = db
        .query_row("SELECT id FROM sessions", [], |r| r.get(0))
        .unwrap();
    repl(dir, "read-only", b"/compact\n/quit\n").await;
    db.execute_batch(
        "CREATE TRIGGER reject_upgrade BEFORE UPDATE OF settings ON sessions
        WHEN json_extract(OLD.settings, '$.exec.profile') = 'build'
        BEGIN SELECT RAISE(ABORT, 'fixture rejects upgrade'); END;",
    )
    .unwrap();
    let log = repl(
        dir,
        "build",
        format!("/resume\n/resume {old} --enable-build\n/settings tool-mode on-demand\n/quit\n")
            .as_bytes(),
    )
    .await;
    assert!(
        log.contains("Resume failed:") && log.contains("Still in session"),
        "{log}"
    );
    let remains_legacy: bool = db.query_row("SELECT json_type(settings, '$.exec.policy_version') IS NULL FROM sessions WHERE id = ?1", [&old], |r| r.get(0)).unwrap();
    assert!(remains_legacy);
    let active_mode: String = db
        .query_row(
            "SELECT json_extract(settings, '$.tools.mode') FROM sessions WHERE id != ?1",
            [&old],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active_mode, "on-demand");
}
