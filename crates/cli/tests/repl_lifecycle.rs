use std::{process::Stdio, time::Duration};

use rusqlite::Connection;
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

const COUNT: usize = 100;

async fn check_drain(quit: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_harness"))
        .current_dir(dir.path())
        .env("MINI_HARNESS_SESSION_DIR", dir.path())
        .env_remove("DEEPSEEK_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // With no dialogues, compact exercises the full queue without a model request.
    stdin
        .write_all("/compact\n".repeat(COUNT).as_bytes())
        .await
        .unwrap();
    if quit {
        // Keep the pipe open so an ignored /quit cannot pass by falling back to EOF.
        stdin.write_all(b"/quit\n/compact\n").await.unwrap();
    } else {
        drop(stdin);
    }
    let output = child.wait_with_output().await.unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    assert_eq!(log.matches("New session ").count(), 1, "{log}");
    assert!(
        !log.contains("Session stopped:") && !log.contains("failed "),
        "{log}"
    );

    let db = Connection::open(dir.path().join("sessions.sqlite3")).unwrap();
    let mut stmt = db
        .prepare("SELECT id, status FROM rounds ORDER BY sequence")
        .unwrap();
    let ids = stmt
        .query_map([], |row| {
            assert_eq!(row.get::<_, String>(1)?, "completed");
            row.get::<_, String>(0)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(ids.len(), COUNT);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let (mut queued, mut started, mut finished) = (0, 0, 0);
    for line in stdout.lines() {
        let mut fields = line.split_whitespace();
        let kind = fields.next().unwrap();
        let id = fields.next().unwrap();
        let index = match kind {
            "queued" => &mut queued,
            "started" => {
                assert!(started < queued);
                assert_eq!(started, finished);
                &mut started
            }
            "finished" => {
                assert!(finished < started);
                &mut finished
            }
            _ => panic!("unexpected REPL output: {line}"),
        };
        assert_eq!(id, ids[*index], "{line}");
        *index += 1;
    }
    assert_eq!((queued, started, finished), (COUNT, COUNT, COUNT));
}

#[tokio::test]
async fn quit_drains_accepted_rounds_and_stops_reading_input() {
    timeout(Duration::from_secs(15), check_drain(true))
        .await
        .expect("REPL did not exit on /quit");
}

#[tokio::test]
async fn eof_drains_accepted_rounds_and_exits() {
    timeout(Duration::from_secs(15), check_drain(false))
        .await
        .expect("REPL did not exit on EOF");
}
