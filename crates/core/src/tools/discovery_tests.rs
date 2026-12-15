use std::{collections::BTreeSet, fs, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{APPLY_PATCH, JsonSchema, ToolMode, ToolSettings, ToolSetup, tool_search};
use crate::{
    Event, HarnessError, Op, Result, RoundOutcome, SessionHandle, SessionSettings, SessionStore,
    ToolCallOutcome,
    model::{Model, ModelResponse, Prompt, ScriptedModel, ToolBatch, ToolCall, ToolDefinition},
};

fn configured(workspace: &std::path::Path, mode: ToolMode) -> SessionSettings {
    let mut settings = SessionSettings::new(workspace.to_path_buf());
    settings.tools.allowed_tools = Some(vec![APPLY_PATCH.to_owned()]);
    settings.tools.mode = mode;
    settings
}

#[test]
fn router_combines_mode_and_policy_with_round_discoveries() {
    let folder = tempfile::tempdir().unwrap();
    let mut settings = configured(folder.path(), ToolMode::OnDemand);
    let mut tools = ToolSetup::builtins(&settings).unwrap();
    let empty = BTreeSet::new();
    let discovered = BTreeSet::from([APPLY_PATCH.to_owned(), "unregistered".to_owned()]);
    assert_eq!(
        tools.build_router(true, &empty).definitions()[0].name,
        tool_search::NAME
    );
    assert!(
        tools
            .build_router(true, &empty)
            .handler(APPLY_PATCH)
            .is_none()
    );
    let visible = tools.build_router(true, &discovered);
    assert!(visible.handler(APPLY_PATCH).is_some());
    assert!(visible.handler("unregistered").is_none());
    assert!(
        tools
            .build_router(false, &discovered)
            .definitions()
            .is_empty()
    );

    tools.settings.allowed_tools = Some(Vec::new());
    assert!(
        tools
            .build_router(true, &discovered)
            .definitions()
            .is_empty()
    );

    settings.tools.mode = ToolMode::Direct;
    let direct = ToolSetup::builtins(&settings).unwrap();
    let router = direct.build_router(true, &empty);
    assert!(router.handler(APPLY_PATCH).is_some());
    assert!(router.handler(tool_search::NAME).is_none());

    let old: ToolSettings = serde_json::from_value(json!({
        "supports_tool_calls": true, "allowed_tools": [APPLY_PATCH]
    }))
    .unwrap();
    assert_eq!(old.mode, ToolMode::Direct);
}

#[test]
fn search_returns_a_stable_bounded_set_of_registered_names() {
    let definitions =
        ["apply_patch", "delta", "charlie", "bravo", "alpha"].map(|name| ToolDefinition {
            name: name.to_owned(),
            description: "Edit a file with a patch".to_owned(),
            parameters: JsonSchema::object([], &[]),
        });
    let candidates: Vec<_> = definitions.iter().collect();
    let result = tool_search::execute(r#"{"query":"edit file"}"#, &candidates);
    assert_eq!(result.discovered, ["alpha", "apply_patch", "bravo"]);
    let text: Value = serde_json::from_str(&result.output.text).unwrap();
    assert_eq!(
        text["tools"][1],
        json!({"name":APPLY_PATCH,"description":"Edit a file with a patch"})
    );
    assert_eq!(
        tool_search::execute(r#"{"query":"APPLY_PATCH"}"#, &candidates).discovered[0],
        APPLY_PATCH,
    );
    let unknown = tool_search::execute(r#"{"query":"unregistered"}"#, &candidates);
    assert!(!unknown.output.is_error);
    assert!(unknown.discovered.is_empty());
    assert!(
        tool_search::execute(r#"{"query":" "}"#, &candidates)
            .output
            .is_error
    );
}

struct ObservedModel {
    script: ScriptedModel,
    prompts: mpsc::UnboundedSender<Prompt>,
}

impl Model for ObservedModel {
    async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
        self.prompts.send(prompt.clone()).unwrap();
        self.script.generate(prompt).await
    }
}

fn observed(
    responses: Vec<ModelResponse>,
) -> (Arc<ObservedModel>, mpsc::UnboundedReceiver<Prompt>) {
    let (prompts, receiver) = mpsc::unbounded_channel();
    (
        Arc::new(ObservedModel {
            script: ScriptedModel::with_responses(responses),
            prompts,
        }),
        receiver,
    )
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        assistant_text: None,
    }
}

fn batch(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse::ToolCalls(ToolBatch {
        assistant_text: None,
        calls,
    })
}

async fn run(handle: &mut SessionHandle) -> Vec<(String, ToolCallOutcome, String)> {
    let id = handle
        .submit_round("edit the test fixture".to_owned())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut results = Vec::new();
        loop {
            match handle.next_event().await.unwrap() {
                Event::ToolFinished {
                    id: finished,
                    call_id,
                    outcome,
                    text,
                    ..
                } if id == finished => {
                    results.push((call_id, outcome, text));
                }
                Event::Finished {
                    id: finished,
                    outcome,
                } if id == finished => {
                    assert!(matches!(outcome, RoundOutcome::Completed(_)));
                    return results;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap()
}

fn assert_tools(prompt: Prompt, names: &[&str]) {
    assert_eq!(
        prompt
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        names
    );
}

#[tokio::test]
async fn tool_mode_changes_next_prompt_and_survives_resume_without_expanding_access() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let mut settings = configured(temp.path(), ToolMode::Direct);
    let done = || ModelResponse::FinalText("done".to_owned());
    let search = call("find", tool_search::NAME, json!({"query":"apply_patch"}));
    let (model, mut prompts) = observed(vec![done(), batch(vec![search]), done()]);
    let mut handle = SessionHandle::new(store.clone(), settings.clone(), |_| Ok(model))
        .await
        .unwrap();
    let id = handle.session_id();
    run(&mut handle).await;
    assert_tools(prompts.try_recv().unwrap(), &[APPLY_PATCH]);

    settings.tools.mode = ToolMode::OnDemand;
    assert!(
        handle
            .submit_op(Op::SetToolMode {
                mode: ToolMode::OnDemand
            })
            .await
            .unwrap()
            .is_none()
    );
    let db = rusqlite::Connection::open(temp.path().join("sessions/sessions.sqlite3")).unwrap();
    let saved: String = db
        .query_row(
            "SELECT settings FROM sessions WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<SessionSettings>(&saved).unwrap(),
        settings
    );
    assert_eq!(run(&mut handle).await[0].1, ToolCallOutcome::Succeeded);
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    assert_tools(
        prompts.try_recv().unwrap(),
        &[APPLY_PATCH, tool_search::NAME],
    );
    handle.join().await.unwrap();

    let (model, mut prompts) = observed(vec![done(), done()]);
    let mut resumed = SessionHandle::get(store, id, |saved| {
        assert_eq!(saved, &settings);
        Ok(model)
    })
    .await
    .unwrap();
    assert_eq!(resumed.take_resume_transcript().len(), 2);
    run(&mut resumed).await;
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    resumed
        .submit_op(Op::SetToolMode {
            mode: ToolMode::Direct,
        })
        .await
        .unwrap();
    run(&mut resumed).await;
    assert_tools(prompts.try_recv().unwrap(), &[APPLY_PATCH]);
    resumed.join().await.unwrap();
}

#[tokio::test]
async fn tool_mode_write_failure_stops_submissions_and_preserves_the_saved_mode() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let settings = configured(temp.path(), ToolMode::Direct);
    let handle = SessionHandle::new(store.clone(), settings.clone(), |_| {
        Ok(Arc::new(ScriptedModel::default()))
    })
    .await
    .unwrap();
    let id = handle.session_id();
    let db = rusqlite::Connection::open(temp.path().join("sessions/sessions.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_mode BEFORE UPDATE OF settings ON sessions
        BEGIN SELECT RAISE(ABORT, 'test mode write failure'); END;",
    )
    .unwrap();
    let change = || Op::SetToolMode {
        mode: ToolMode::OnDemand,
    };
    assert!(matches!(
        handle.submit_op(change()).await,
        Err(HarnessError::SessionStorage(_))
    ));
    assert!(
        handle
            .submit_round("must not run".to_owned())
            .await
            .is_err()
    );
    handle.join().await.unwrap();

    let (model, mut prompts) = observed(vec![ModelResponse::FinalText("ok".to_owned())]);
    let mut resumed = SessionHandle::get(store, id, |saved| {
        assert_eq!(saved, &settings);
        Ok(model)
    })
    .await
    .unwrap();
    run(&mut resumed).await;
    assert_tools(prompts.try_recv().unwrap(), &[APPLY_PATCH]);
    resumed.join().await.unwrap();
}

#[tokio::test]
async fn discoveries_apply_after_the_batch_and_reset_on_new_round_and_resume() {
    use crate::model::HistoryItem;

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let file = workspace.join("fixture.txt");
    fs::write(&file, "value=17\n").unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let patch = |id| {
        call(
            id,
            APPLY_PATCH,
            json!({"path":"fixture.txt","old_text":"17","new_text":"23"}),
        )
    };
    let premature = patch("premature");
    let search = call("search", tool_search::NAME, json!({"query":"edit file"}));
    let again = call(
        "search-again",
        tool_search::NAME,
        json!({"query":"apply_patch"}),
    );
    let done = || ModelResponse::FinalText("done".to_owned());
    let (model, mut prompts) = observed(vec![
        batch(vec![search, premature, again]),
        batch(vec![patch("authorized")]),
        done(),
        batch(vec![patch("new-round")]),
        done(),
    ]);
    let mut handle = SessionHandle::new(
        store.clone(),
        configured(&workspace, ToolMode::OnDemand),
        |_| Ok(model),
    )
    .await
    .unwrap();
    let id = handle.session_id();
    let results = run(&mut handle).await;
    assert_eq!(
        results
            .iter()
            .map(|(id, outcome, _)| (id.as_str(), *outcome))
            .collect::<Vec<_>>(),
        [
            ("search", ToolCallOutcome::Succeeded),
            ("premature", ToolCallOutcome::Rejected),
            ("search-again", ToolCallOutcome::Succeeded),
            ("authorized", ToolCallOutcome::Succeeded),
        ]
    );
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    let next = prompts.try_recv().unwrap();
    assert!(next.history.iter().any(|item| matches!(
        item, HistoryItem::ToolResult { call_id, text, is_error: false }
        if call_id == "search" && text.contains(APPLY_PATCH)
    )));
    let schema = serde_json::to_value(&next.tools[0].parameters).unwrap();
    assert_eq!(schema["required"], json!(["path", "old_text", "new_text"]));
    assert_tools(next, &[APPLY_PATCH, tool_search::NAME]);
    assert_tools(
        prompts.try_recv().unwrap(),
        &[APPLY_PATCH, tool_search::NAME],
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "value=23\n");

    assert_eq!(run(&mut handle).await[0].1, ToolCallOutcome::Rejected);
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    handle.join_with_events(|_| {}).await.unwrap();

    let (model, mut prompts) = observed(vec![batch(vec![patch("after-resume")]), done()]);
    let mut resumed = SessionHandle::get(store, id, |saved| {
        assert_eq!(saved.tools.mode, ToolMode::OnDemand);
        Ok(model)
    })
    .await
    .unwrap();
    assert_eq!(resumed.take_resume_transcript().len(), 2);
    assert_eq!(run(&mut resumed).await[0].1, ToolCallOutcome::Rejected);
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    resumed.join_with_events(|_| {}).await.unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "value=23\n");
}

#[tokio::test]
async fn a_search_result_write_failure_cannot_start_the_next_step() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let sessions = temp.path().join("sessions");
    let (model, mut prompts) = observed(vec![batch(vec![call(
        "search",
        tool_search::NAME,
        json!({"query":"apply_patch"}),
    )])]);
    let handle = SessionHandle::new(
        SessionStore::new(sessions.clone()),
        configured(&workspace, ToolMode::OnDemand),
        |_| Ok(model),
    )
    .await
    .unwrap();
    let db = rusqlite::Connection::open(sessions.join("sessions.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_search_result BEFORE UPDATE ON tool_invocations
         WHEN NEW.result_sequence IS NOT NULL BEGIN SELECT RAISE(ABORT, 'test search write failure'); END;",
    ).unwrap();
    handle.submit_round("find a tool".to_owned()).await.unwrap();
    let mut failed = false;
    tokio::time::timeout(
        Duration::from_secs(5),
        handle.join_with_events(|event| match event {
            Event::ToolFinished { .. } => panic!("uncommitted search result escaped"),
            Event::Finished {
                outcome: RoundOutcome::Failed(_),
                ..
            } => failed = true,
            _ => {}
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(failed);
    assert_tools(prompts.try_recv().unwrap(), &[tool_search::NAME]);
    assert!(prompts.try_recv().is_err());
}
