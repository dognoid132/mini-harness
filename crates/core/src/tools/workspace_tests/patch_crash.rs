use std::{
    fs, future,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    sync::{Notify, mpsc},
    time::{sleep, timeout},
};

use super::{APPLY_PATCH, configured};
use crate::{
    Event, Result, RoundOutcome, SessionHandle, SessionStore,
    model::{
        HistoryItem, Model, ModelResponse, Prompt, RoundInterruption, ScriptedModel, ToolBatch,
        ToolCall, ToolDefinition,
    },
    tools::{
        JsonSchema, Tool, ToolExecutionContext, ToolFuture, ToolOutput, ToolRegistry, ToolSetup,
        apply_patch::ApplyPatch, workspace::Workspace,
    },
};

const FIXTURE_DIR: &str = "MINI_HARNESS_B11_PATCH_CRASH_DIR";
const READ_TOOL: &str = "fixture_read";
const READ_ID: &str = "read-before-patch";
const PATCH_ID: &str = "interrupted-patch";
const ORIGINAL: &str = "value=17\n";
const EDITED: &str = "value=23\n";

struct FixtureRead(PathBuf);

impl Tool for FixtureRead {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: READ_TOOL.to_owned(),
            description: "Read the test fixture.".to_owned(),
            parameters: JsonSchema::object([], &[]),
        }
    }

    fn execute<'a>(&'a self, _: &'a ToolCall, _: &'a ToolExecutionContext) -> ToolFuture<'a> {
        Box::pin(async {
            ToolOutput {
                text: fs::read_to_string(&self.0).unwrap(),
                is_error: false,
            }
        })
    }
}

struct PauseAfterPatch {
    patch: ApplyPatch,
    applied: Arc<Notify>,
}

impl Tool for PauseAfterPatch {
    fn definition(&self) -> ToolDefinition {
        self.patch.definition()
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        context: &'a ToolExecutionContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let result = self.patch.execute(call, context).await;
            assert!(!result.is_error, "real patch failed: {}", result.text);
            // Hold the tool future open so sampling cannot commit the patch result.
            self.applied.notify_one();
            future::pending().await
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    session: String,
    interrupted_round: String,
    queued_round: String,
}

#[tokio::test]
#[ignore = "subprocess fixture for the B11 crash recovery test"]
async fn child_waits_after_applying_patch() {
    let Some(directory) = std::env::var_os(FIXTURE_DIR).map(PathBuf::from) else {
        return;
    };
    let workspace = directory.join("repo");
    let mut settings = configured(&workspace, &[APPLY_PATCH]);
    settings.execution.tool_timeout = Duration::from_secs(60);
    let store = SessionStore::new(directory.join("sessions"));
    let applied = Arc::new(Notify::new());
    let mut session = SessionHandle::new_with_tools(store, settings, |settings| {
        let mut registry = ToolRegistry::default();
        registry.register(FixtureRead(workspace.join("target.txt")))?;
        registry.register(PauseAfterPatch {
            patch: ApplyPatch {
                workspace: Arc::new(Workspace::open(&workspace)?),
            },
            applied: Arc::clone(&applied),
        })?;
        // The read handler exists only in this fixture. The persisted policy permits the real patch.
        let mut tools = settings.tools.clone();
        tools
            .allowed_tools
            .as_mut()
            .unwrap()
            .push(READ_TOOL.to_owned());
        let model = ScriptedModel::with_responses([
            ModelResponse::FinalText("first reply".to_owned()),
            ModelResponse::FinalText("second reply".to_owned()),
            ModelResponse::ToolCalls(ToolBatch {
                assistant_text: None,
                calls: vec![
                    ToolCall {
                        id: READ_ID.to_owned(),
                        name: READ_TOOL.to_owned(),
                        arguments: "{}".to_owned(),
                        assistant_text: None,
                    },
                    ToolCall {
                        id: PATCH_ID.to_owned(),
                        name: APPLY_PATCH.to_owned(),
                        arguments: json!({
                            "path": "target.txt", "old_text": ORIGINAL, "new_text": EDITED
                        })
                        .to_string(),
                        assistant_text: None,
                    },
                ],
            }),
        ]);
        Ok((Arc::new(model), Arc::new(ToolSetup::new(registry, tools))))
    })
    .await
    .unwrap();

    for input in ["first question", "second question"] {
        let round = session
            .submit_round(input.to_owned())
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if let Event::Finished { id, outcome } = session.next_event().await.unwrap() {
                    assert_eq!(id, round);
                    assert!(matches!(outcome, RoundOutcome::Completed(_)));
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    let interrupted_round = session
        .submit_round("edit the fixture".to_owned())
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), applied.notified())
        .await
        .unwrap();
    let queued_round = session
        .submit_round("old queued question".to_owned())
        .await
        .unwrap()
        .unwrap();
    let checkpoint = Checkpoint {
        session: session.session_id().to_string(),
        interrupted_round: interrupted_round.to_string(),
        queued_round: queued_round.to_string(),
    };
    let temporary = directory.join("ready.tmp");
    fs::write(&temporary, serde_json::to_vec(&checkpoint).unwrap()).unwrap();
    fs::rename(temporary, directory.join("ready")).unwrap();
    future::pending::<()>().await;
}

struct FixtureChild(Child);

impl Drop for FixtureChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

async fn wait_for_checkpoint(child: &mut FixtureChild, path: &Path) -> Checkpoint {
    timeout(Duration::from_secs(10), async {
        loop {
            match fs::read(path) {
                Ok(contents) => return serde_json::from_slice(&contents).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("reading crash checkpoint: {error}"),
            }
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "fixture exited before the checkpoint"
            );
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture never reached the post-patch checkpoint")
}

struct CaptureFollowUp(mpsc::UnboundedSender<Prompt>);

impl Model for CaptureFollowUp {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        self.0.send(prompt).unwrap();
        Ok(ModelResponse::FinalText("follow-up reply".to_owned()))
    }
}

#[tokio::test]
async fn resume_after_process_exit_does_not_replay_applied_patch_without_a_result() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let target = workspace.join("target.txt");
    fs::write(&target, ORIGINAL).unwrap();
    let mut child = FixtureChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "--nocapture",
                "tools::workspace_tests::patch_crash::child_waits_after_applying_patch",
            ])
            .env(FIXTURE_DIR, folder.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let checkpoint = wait_for_checkpoint(&mut child, &folder.path().join("ready")).await;
    let store_path = folder.path().join("sessions");
    let database = Connection::open(store_path.join("sessions.sqlite3")).unwrap();

    let round_status = |id: &str| {
        database
            .query_row(
                "SELECT status FROM rounds WHERE id = ?1 AND session_id = ?2",
                (id, &checkpoint.session),
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let invocations = || {
        let mut query = database
            .prepare(
                "SELECT call_id, status, result_sequence FROM tool_invocations
             WHERE round_id = ?1 ORDER BY step, ordinal",
            )
            .unwrap();
        query
            .query_map([&checkpoint.interrupted_round], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(fs::read_to_string(&target).unwrap(), EDITED);
    assert_eq!(round_status(&checkpoint.interrupted_round), "running");
    assert_eq!(round_status(&checkpoint.queued_round), "queued");
    let before = invocations();
    assert!(matches!(
        before.as_slice(),
        [(read, read_status, Some(_)), (patch, patch_status, None)]
        if read == READ_ID && read_status == "succeeded"
            && patch == PATCH_ID && patch_status == "running"
    ));
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());

    let id = checkpoint.session.parse().unwrap();
    let (prompts, mut observed) = mpsc::unbounded_channel();
    let mut resumed = SessionHandle::get(SessionStore::new(store_path), id, |settings| {
        assert_eq!(
            settings.tools.allowed_tools.as_deref().unwrap(),
            [APPLY_PATCH]
        );
        Ok(Arc::new(CaptureFollowUp(prompts)))
    })
    .await
    .unwrap();
    let transcript = resumed.take_resume_transcript();
    assert_eq!(
        transcript
            .iter()
            .map(|turn| (turn.prompt.as_str(), turn.reply.as_str()))
            .collect::<Vec<_>>(),
        [
            ("first question", "first reply"),
            ("second question", "second reply")
        ],
    );
    assert!(observed.try_recv().is_err());

    let follow = resumed
        .submit_round("inspect the current workspace".to_owned())
        .await
        .unwrap()
        .unwrap();
    let mut completed = false;
    timeout(
        Duration::from_secs(5),
        resumed.join_with_events(|event| match event {
            Event::ToolStarted { name, .. } => panic!("unexpected tool replay: {name}"),
            Event::ToolFinished { call_id, .. } => panic!("unexpected replay result: {call_id}"),
            Event::Started(id) => assert_eq!(id, follow),
            Event::Finished { id, outcome } => {
                assert_eq!(id, follow);
                assert!(
                    matches!(outcome, RoundOutcome::Completed(reply) if reply == "follow-up reply")
                );
                completed = true;
            }
            _ => {}
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(completed);

    let prompt = observed.try_recv().unwrap();
    assert!(prompt.tools.iter().any(|tool| tool.name == APPLY_PATCH));
    assert!(
        matches!(
            prompt.history.as_slice(),
            [
                HistoryItem::User(first), HistoryItem::Assistant(first_reply),
                HistoryItem::User(second), HistoryItem::Assistant(second_reply),
                HistoryItem::User(interrupted), HistoryItem::ToolCallBatch(batch),
                HistoryItem::ToolResult { call_id, text, is_error: false },
                HistoryItem::RoundInterrupted(RoundInterruption::Incomplete),
                HistoryItem::User(follow_up),
            ] if first == "first question" && first_reply == "first reply"
                && second == "second question" && second_reply == "second reply"
                && interrupted == "edit the fixture"
                && batch.calls.len() == 1 && batch.calls[0].id == READ_ID
                && call_id == READ_ID && text == ORIGINAL && follow_up == "inspect the current workspace"
        ),
        "unexpected recovered history: {:?}",
        prompt.history
    );
    assert!(observed.try_recv().is_err());
    assert_eq!(invocations(), before);
    assert_eq!(round_status(&checkpoint.interrupted_round), "running");
    assert_eq!(round_status(&checkpoint.queued_round), "queued");
    assert_eq!(fs::read_to_string(&target).unwrap(), EDITED);
}
