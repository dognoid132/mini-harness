#[cfg(target_os = "macos")]
mod build;
mod patch_crash;

use std::os::unix::fs::symlink;
use std::{collections::BTreeSet, fs};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{APPLY_PATCH, EXEC_COMMAND, ToolOutput, ToolScope, ToolSetup};
use crate::{SessionSettings, model::ToolCall};

async fn invoke(setup: &ToolSetup, name: &str, arguments: Value) -> ToolOutput {
    let router = setup.build_router(true, &BTreeSet::new());
    let tool = router.handler(name).unwrap();
    let scope = ToolScope::default();
    let context = scope.start(CancellationToken::new());
    let call = ToolCall {
        id: "test-call".to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        assistant_text: None,
    };
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tool.execute(&call, &context),
    )
    .await;
    scope
        .clean_up(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    output.unwrap().output
}

fn configured(workspace: &std::path::Path, names: &[&str]) -> SessionSettings {
    let mut settings = SessionSettings::new(workspace.to_path_buf());
    settings.tools.allowed_tools = Some(names.iter().map(|name| (*name).to_owned()).collect());
    settings
}

#[tokio::test]
async fn workspace_tools_are_opt_in_and_patch_checks_the_target_and_expected_content() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let outside = folder.path().join("outside.txt");
    fs::write(&outside, "external\n").unwrap();
    fs::write(workspace.join("target.txt"), "first\nvalue=7\nlast\n").unwrap();
    fs::write(workspace.join("ambiguous.txt"), "aaa").unwrap();
    symlink(&outside, workspace.join("link.txt")).unwrap();
    symlink(folder.path(), workspace.join("link_dir")).unwrap();

    let default = ToolSetup::builtins(&SessionSettings::new(workspace.clone())).unwrap();
    assert!(
        default
            .build_router(true, &BTreeSet::new())
            .handler(EXEC_COMMAND)
            .is_none()
    );
    assert!(
        default
            .build_router(true, &BTreeSet::new())
            .handler(APPLY_PATCH)
            .is_none()
    );
    let patch = ToolSetup::builtins(&configured(&workspace, &[APPLY_PATCH])).unwrap();
    for (file, text) in [
        ("../outside.txt", "external"),
        (outside.to_str().unwrap(), "external"),
        ("link.txt", "external"),
        ("link_dir/outside.txt", "external"),
        ("target.txt", "wrong"),
        ("ambiguous.txt", "aa"),
    ] {
        let rejected = invoke(
            &patch,
            APPLY_PATCH,
            json!({
                "path": file, "old_text": text, "new_text": "unexpected"
            }),
        )
        .await;
        assert!(rejected.is_error, "{file}: {}", rejected.text);
    }
    let scope = ToolScope::default();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let context = scope.start(cancelled);
    let router = patch.build_router(true, &BTreeSet::new());
    let tool = router.handler(APPLY_PATCH).unwrap();
    let call = ToolCall {
        id: "cancel-patch".to_owned(),
        name: APPLY_PATCH.to_owned(),
        arguments: json!({"path": "target.txt", "old_text": "value=7", "new_text": "value=99"})
            .to_string(),
        assistant_text: None,
    };
    assert!(tool.execute(&call, &context).await.output.is_error);
    scope
        .clean_up(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(workspace.join("target.txt")).unwrap(),
        "first\nvalue=7\nlast\n"
    );
    let result = invoke(
        &patch,
        APPLY_PATCH,
        json!({
            "path": "target.txt", "old_text": "value=7", "new_text": "value=8"
        }),
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    assert!(result.text.contains("--- a/target.txt\n+++ b/target.txt"));
    assert!(result.text.contains("-value=7\n+value=8"));
    assert_eq!(
        fs::read_to_string(workspace.join("target.txt")).unwrap(),
        "first\nvalue=8\nlast\n"
    );
    assert_eq!(fs::read_to_string(outside).unwrap(), "external\n");
    assert!(!fs::read_dir(&workspace).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".mini-harness-patch")
    }));
}

#[cfg(target_os = "macos")]
#[ignore = "requires permission to launch Seatbelt outside any outer sandbox"]
#[tokio::test]
async fn macos_shell_is_read_only_bounded_and_reaps_background_processes() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(workspace.join("src")).unwrap();
    fs::write(workspace.join("src/lib.rs"), "fixture source\n").unwrap();
    fs::write(folder.path().join("private.txt"), "outside secret\n").unwrap();
    symlink(folder.path(), workspace.join("escape")).unwrap();
    let tools = ToolSetup::builtins(&configured(&workspace, &[EXEC_COMMAND])).unwrap();
    for workdir in ["../", "escape", "/tmp"] {
        let output = invoke(
            &tools,
            EXEC_COMMAND,
            json!({"cmd": "pwd", "workdir": workdir}),
        )
        .await;
        assert!(output.is_error);
        assert!(output.text.contains("workspace"), "{}", output.text);
    }
    let output = invoke(&tools, EXEC_COMMAND, json!({
        "cmd": "cat lib.rs | grep fixture; print -r -- \"${DEEPSEEK_API_KEY-unset}\"; print -u2 stderr-ok",
        "workdir": "src",
    })).await;
    assert!(!output.is_error, "{}", output.text);
    let body: Value = serde_json::from_str(&output.text).unwrap();
    assert_eq!(body["stdout"], "fixture source\nunset\n");
    assert_eq!(body["stderr"], "stderr-ok\n");

    for command in [
        "cat ../private.txt",
        "cat escape/private.txt",
        "print denied > src/lib.rs",
    ] {
        let output = invoke(&tools, EXEC_COMMAND, json!({"cmd": command})).await;
        assert!(output.is_error, "{}", output.text);
        let body: Value = serde_json::from_str(&output.text).unwrap();
        assert!(!body["stdout"].as_str().unwrap().contains("outside secret"));
        assert!(
            body["stderr"].as_str().unwrap().contains("not permitted"),
            "{}",
            output.text
        );
    }
    assert_eq!(
        fs::read_to_string(workspace.join("src/lib.rs")).unwrap(),
        "fixture source\n"
    );
    let output = invoke(
        &tools,
        EXEC_COMMAND,
        json!({"cmd": "printf '%20000s' x; printf '%20000s' y >&2; exit 7"}),
    )
    .await;
    assert!(output.is_error);
    let body: Value = serde_json::from_str(&output.text).unwrap();
    assert_eq!(body["exit_code"], 7);
    assert_eq!(body["truncated"], true);
    assert_eq!(body["stdout"].as_str().unwrap().len(), 8192);
    assert_eq!(body["stderr"].as_str().unwrap().len(), 8192);

    let output = invoke(
        &tools,
        EXEC_COMMAND,
        json!({"cmd": "sleep 40 & print -- $!"}),
    )
    .await;
    assert!(!output.is_error, "{}", output.text);
    let body: Value = serde_json::from_str(&output.text).unwrap();
    let pid = body["stdout"]
        .as_str()
        .unwrap()
        .trim()
        .parse::<libc::pid_t>()
        .unwrap();
    wait_until_reaped(pid).await;
}

#[cfg(target_os = "macos")]
async fn wait_until_reaped(pid: libc::pid_t) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            // SAFETY: a positive fixture PID is queried with signal 0.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("command descendant was not reaped");
}

#[cfg(target_os = "macos")]
async fn find_fixture_child(argument: &str) -> libc::pid_t {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let listing = tokio::process::Command::new("/bin/ps")
                .args(["-ax", "-o", "pid=", "-o", "args="])
                .output()
                .await
                .unwrap();
            for line in String::from_utf8_lossy(&listing.stdout).lines() {
                let mut fields = line.split_whitespace();
                let Some(pid) = fields.next() else { continue };
                if matches!(fields.next(), Some("sleep" | "/bin/sleep"))
                    && fields.next() == Some(argument)
                {
                    return pid.parse().unwrap();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture child never started")
}

#[cfg(target_os = "macos")]
#[ignore = "requires permission to launch Seatbelt outside any outer sandbox"]
#[tokio::test]
async fn macos_resumed_build_profile_keeps_read_only_sources_and_command_deadline() {
    use crate::{
        Event, ExecProfile, SessionHandle, SessionStore, ToolCallOutcome,
        model::{ModelResponse, ScriptedModel, ToolBatch},
    };
    use std::{sync::Arc, time::Duration};

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let file = workspace.join("target.txt");
    fs::write(&file, "original").unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let mut settings = configured(&workspace, &[EXEC_COMMAND]);
    settings.exec.profile = ExecProfile::Build;
    settings.exec.command_timeout = Some(Duration::from_secs(1));
    let handle = SessionHandle::new(store.clone(), settings, |_| {
        Ok(Arc::new(ScriptedModel::default()))
    })
    .await
    .unwrap();
    let id = handle.session_id();
    handle.join().await.unwrap();

    let calls = [
        "cat target.txt",
        "print changed > target.txt",
        "git --version",
        "sleep 5",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, cmd)| ToolCall {
        id: format!("call-{i}"),
        name: EXEC_COMMAND.to_owned(),
        arguments: json!({"cmd":cmd}).to_string(),
        assistant_text: None,
    })
    .collect();
    let model = ScriptedModel::with_responses([
        ModelResponse::ToolCalls(ToolBatch {
            assistant_text: None,
            calls,
        }),
        ModelResponse::FinalText("done".to_owned()),
    ]);
    let handle = SessionHandle::get(store, id, |_| Ok(Arc::new(model)))
        .await
        .unwrap();
    handle
        .submit_round("execute".to_owned())
        .await
        .unwrap()
        .unwrap();
    let mut outcomes = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(8),
        handle.join_with_events(|event| {
            if let Event::ToolFinished { outcome, .. } = event {
                outcomes.push(outcome);
            }
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        outcomes,
        [
            ToolCallOutcome::Succeeded,
            ToolCallOutcome::Failed,
            ToolCallOutcome::Succeeded,
            ToolCallOutcome::TimedOut,
        ]
    );
    assert_eq!(fs::read_to_string(file).unwrap(), "original");
}

#[cfg(target_os = "macos")]
#[ignore = "requires permission to launch Seatbelt outside any outer sandbox"]
#[tokio::test]
async fn macos_round_timeout_and_cancel_reap_the_child_before_the_next_round() {
    use crate::{
        Event, Op, RoundOutcome, SessionHandle, SessionStore, ToolCallOutcome,
        model::{ModelResponse, ScriptedModel},
    };
    use std::{sync::Arc, time::Duration};

    for (cargo, cancel) in [(false, false), (false, true), (true, false), (true, true)] {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("repo");
        fs::create_dir(&workspace).unwrap();
        let store = SessionStore::new(temp.path().join("sessions"));
        let mut settings = configured(&workspace, &[EXEC_COMMAND]);
        settings.execution.tool_timeout = Duration::from_secs(4);
        let argument = if cancel { "69.72139" } else { "68.72139" };
        let cmd = if cargo {
            settings.exec.profile = crate::ExecProfile::Build;
            build::fixture(&workspace);
            fs::write(
                workspace.join("build.rs"),
                format!(
                    r#"
                fn main() {{
                    std::process::Command::new("/bin/sleep").arg("{argument}").status().unwrap();
                }}
            "#
                ),
            )
            .unwrap();
            "exec cargo check --frozen".to_owned()
        } else {
            format!("sleep {argument} & wait")
        };
        let call = ToolCall {
            id: "fixture-call".to_owned(),
            name: EXEC_COMMAND.to_owned(),
            arguments: json!({"cmd": cmd}).to_string(),
            assistant_text: None,
        };
        // Each round starts a new model step counter, so use a response queue across rounds.
        let model = Arc::new(ScriptedModel::with_responses([
            ModelResponse::ToolCalls(call.into()),
            ModelResponse::FinalText("ok".to_owned()),
            ModelResponse::FinalText("ok".to_owned()),
        ]));
        let mut handle = SessionHandle::new(store, settings, |_| Ok(model))
            .await
            .unwrap();
        let first = handle
            .submit_round("execute".to_owned())
            .await
            .unwrap()
            .unwrap();
        let next = handle
            .submit_round("next".to_owned())
            .await
            .unwrap()
            .unwrap();
        let pid = find_fixture_child(argument).await;
        // The group leader is the shell or Cargo. Both it and the build child
        // must be gone when the terminal event is published.
        // SAFETY: getpgid queries the existing fixture PID and cannot signal it.
        let leader = unsafe { libc::getpgid(pid) };
        assert!(leader > 1);
        if cancel {
            handle
                .submit_op(Op::Cancel {
                    round_id: first.clone(),
                })
                .await
                .unwrap();
        }

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut completed = false;
            let mut result_seen = false;
            loop {
                match handle.next_event().await.unwrap() {
                    Event::ToolFinished { id, outcome, .. } if id == first => {
                        assert!(matches!(
                            (cancel, outcome),
                            (true, ToolCallOutcome::Cancelled) | (false, ToolCallOutcome::TimedOut)
                        ));
                        result_seen = true;
                    }
                    Event::Finished { id, outcome } if id == first => {
                        assert!(matches!(
                            (cancel, outcome),
                            (true, RoundOutcome::Cancelled) | (false, RoundOutcome::Completed(_))
                        ));
                        wait_until_reaped(pid).await;
                        wait_until_reaped(leader).await;
                        assert!(result_seen);
                        completed = true;
                    }
                    Event::Started(id) if id == next => {
                        assert!(completed);
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        handle.join_with_events(|_| {}).await.unwrap();
    }
}

#[tokio::test]
async fn resume_does_not_replay_a_patch_when_its_result_could_not_be_saved() {
    use crate::{
        Event, RoundOutcome, SessionHandle, SessionStore,
        model::{ModelResponse, ScriptedModel},
    };
    use std::sync::Arc;

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let target = workspace.join("target.txt");
    fs::write(&target, "value=7\n").unwrap();
    let store_dir = temp.path().join("sessions");
    let store = SessionStore::new(store_dir.clone());
    let settings = configured(&workspace, &[APPLY_PATCH]);
    let call = ToolCall {
        id: "patch".to_owned(),
        name: APPLY_PATCH.to_owned(),
        arguments: json!({"path": "target.txt", "old_text": "value=7", "new_text": "value=8"})
            .to_string(),
        assistant_text: None,
    };
    let mut handle = SessionHandle::new(store.clone(), settings, |_| {
        Ok(Arc::new(ScriptedModel::with_responses([
            ModelResponse::ToolCalls(call.into()),
        ])))
    })
    .await
    .unwrap();
    let id = handle.session_id();
    let db = rusqlite::Connection::open(store_dir.join("sessions.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_patch_result BEFORE UPDATE ON tool_invocations
         WHEN NEW.result_sequence IS NOT NULL BEGIN SELECT RAISE(ABORT, 'test patch result failure'); END;",
    ).unwrap();
    handle.submit_round("edit".to_owned()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = handle.next_event().await {
            match event {
                Event::ToolFinished { .. } => panic!("uncommitted tool result was emitted"),
                Event::Finished {
                    outcome: RoundOutcome::Failed(_),
                    ..
                } => return,
                _ => {}
            }
        }
        panic!("round did not report its storage error");
    })
    .await
    .unwrap();
    handle.join_with_events(|_| {}).await.unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "value=8\n");
    let state = || {
        db.query_row(
            "SELECT status, result_sequence FROM tool_invocations",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .unwrap()
    };
    assert_eq!(state(), ("running".to_owned(), None));

    db.execute_batch("DROP TRIGGER fail_patch_result;").unwrap();
    fs::write(&target, "value=7\n").unwrap();
    let mut resumed = SessionHandle::get(store, id, |_| Ok(Arc::new(ScriptedModel::default())))
        .await
        .unwrap();
    assert!(resumed.take_resume_transcript().is_empty());
    resumed.submit_round("status".to_owned()).await.unwrap();
    resumed
        .join_with_events(|event| {
            assert!(!matches!(event, Event::ToolStarted { .. }));
        })
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "value=7\n");
    assert_eq!(state(), ("running".to_owned(), None));
}

#[cfg(target_os = "macos")]
#[ignore = "uses the live DeepSeek API and requires permission to launch Seatbelt"]
#[tokio::test]
async fn b9_live_deepseek_workspace() {
    live_workspace(super::ToolMode::Direct).await;
}

#[cfg(target_os = "macos")]
#[ignore = "uses the live DeepSeek API and requires permission to launch Seatbelt"]
#[tokio::test]
async fn b10_live_deepseek_workspace() {
    live_workspace(super::ToolMode::OnDemand).await;
}

#[cfg(target_os = "macos")]
async fn live_workspace(mode: super::ToolMode) {
    use super::{ToolMode, tool_search};
    use crate::{
        Event, Result, RoundOutcome, SessionHandle, SessionStore, ToolCallOutcome,
        model::{DeepSeekModel, Model, ModelResponse, Prompt},
    };
    use std::{sync::Arc, time::Duration};
    use tokio::sync::mpsc;

    struct ObservedDeepSeek {
        model: DeepSeekModel,
        requests: mpsc::UnboundedSender<(usize, Vec<String>)>,
    }

    impl Model for ObservedDeepSeek {
        fn context_window_tokens(&self) -> Option<usize> {
            self.model.context_window_tokens()
        }

        fn estimate_input_tokens(&self, prompt: &Prompt) -> Result<usize> {
            self.model.estimate_input_tokens(prompt)
        }

        async fn generate(&self, prompt: Prompt) -> Result<ModelResponse> {
            let declarations = prompt.tools.iter().map(|tool| tool.name.clone()).collect();
            self.requests.send((prompt.step, declarations)).unwrap();
            self.model.generate(prompt).await
        }
    }

    const OLD: &str = "pub const REPORT_TIMEOUT_SECS: u32 = 17;";
    const NEW: &str = "pub const REPORT_TIMEOUT_SECS: u32 = 23;";
    let credential = std::env::var("DEEPSEEK_API_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .expect("set DEEPSEEK_API_KEY to run the live workspace fixture");
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("fixture");
    fs::create_dir_all(workspace.join("src")).unwrap();
    let report = workspace.join("src/report.rs");
    fs::write(&report, format!("{OLD}\n")).unwrap();
    fs::write(
        workspace.join("src/unrelated.rs"),
        "pub const UNUSED: u32 = 17;\n",
    )
    .unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let mut settings = configured(&workspace, &[EXEC_COMMAND, APPLY_PATCH]);
    settings.tools.mode = mode;
    settings.context.reply_tokens = 1024;
    let (requests, mut observed) = mpsc::unbounded_channel();
    let mut handle = SessionHandle::new(store, settings, |settings| {
        let model = DeepSeekModel::with_settings(Some(credential), &settings.model)?;
        Ok(Arc::new(ObservedDeepSeek { model, requests }))
    })
    .await
    .unwrap();
    let search_instruction = match mode {
        ToolMode::Direct => "Use apply_patch for the edit.",
        ToolMode::OnDemand => {
            "After reading the source, use tool_search with an English query for the file edit capability. Wait for the discovered tool to be declared before calling it to edit."
        }
    };
    handle.submit_round(format!(
        "Find and read REPORT_TIMEOUT_SECS using exec_command in this fixture. {search_instruction} Change only that constant from 17 to 23. Re-read the edited file with exec_command and report the verified value."
    )).await.unwrap();

    let mut pending = std::collections::HashMap::new();
    let mut succeeded = Vec::new();
    tokio::time::timeout(Duration::from_secs(180), async {
        loop {
            match handle
                .next_event()
                .await
                .expect("live session closed before terminal event")
            {
                Event::ToolStarted {
                    step,
                    call_id,
                    name,
                    ..
                } => {
                    pending.insert((step, call_id), name);
                }
                Event::ToolFinished {
                    step,
                    call_id,
                    outcome,
                    text,
                    ..
                } => {
                    let name = pending.remove(&(step, call_id));
                    if outcome == ToolCallOutcome::Succeeded {
                        succeeded.push((
                            step,
                            name.expect("tool result without matching call"),
                            text,
                        ));
                    } else {
                        eprintln!("step {step}: {name:?} {outcome:?}: {text}");
                    }
                }
                Event::Finished {
                    outcome: RoundOutcome::Completed(reply),
                    ..
                } => {
                    assert!(reply.contains("23"), "{reply}");
                    break;
                }
                Event::Finished {
                    outcome: RoundOutcome::Failed(error),
                    ..
                } => panic!("live round failed: {error}"),
                Event::Finished {
                    outcome: RoundOutcome::Cancelled,
                    ..
                } => panic!("live round cancelled"),
                _ => {}
            }
        }
    })
    .await
    .expect("live round exceeded its deadline");
    handle.join_with_events(|_| {}).await.unwrap();
    assert!(pending.is_empty());
    let mut declarations = std::collections::BTreeMap::new();
    while let Ok((step, names)) = observed.try_recv() {
        declarations.insert(step, names);
    }
    let patches: Vec<_> = succeeded
        .iter()
        .enumerate()
        .filter(|(_, (_, name, _))| name == APPLY_PATCH)
        .collect();
    assert_eq!(patches.len(), 1, "{mode:?}: expected one successful patch");
    let (patch_index, (patch_step, _, diff)) = patches[0];
    let contains = |step: usize, name: &str| declarations[&step].iter().any(|entry| entry == name);
    let exec_read = |(_, name, text): &(usize, String, String), line| {
        name == EXEC_COMMAND
            && serde_json::from_str::<Value>(text).unwrap()["stdout"]
                .as_str()
                .unwrap()
                .contains(line)
    };
    assert!(
        succeeded[..patch_index]
            .iter()
            .any(|result| exec_read(result, OLD))
    );
    assert!(
        succeeded[patch_index + 1..]
            .iter()
            .any(|result| exec_read(result, NEW))
    );
    assert!(contains(1, EXEC_COMMAND));
    assert!(contains(*patch_step, APPLY_PATCH));
    match mode {
        ToolMode::Direct => {
            assert!(contains(1, APPLY_PATCH));
            assert!(
                !declarations
                    .values()
                    .flatten()
                    .any(|name| name == tool_search::NAME)
            );
        }
        ToolMode::OnDemand => {
            let (search_step, _, result) = succeeded
                .iter()
                .find(|(_, name, _)| name == tool_search::NAME)
                .expect("model did not search");
            assert!(contains(1, tool_search::NAME));
            assert!(result.contains(APPLY_PATCH));
            assert!(*search_step < *patch_step);
            assert!((1..=*search_step).all(|step| !contains(step, APPLY_PATCH)));
            assert!(contains(*search_step + 1, APPLY_PATCH));
        }
    }
    assert!(diff.contains(&format!("+{NEW}")));
    assert_eq!(fs::read_to_string(report).unwrap(), format!("{NEW}\n"));
    assert_eq!(
        fs::read_to_string(workspace.join("src/unrelated.rs")).unwrap(),
        "pub const UNUSED: u32 = 17;\n"
    );
    let calls: Vec<_> = succeeded
        .iter()
        .map(|(step, name, _)| (*step, name))
        .collect();
    println!("{mode:?}: {calls:?}; verified 17 -> 23");
}
