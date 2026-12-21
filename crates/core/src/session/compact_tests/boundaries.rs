use super::*;
use std::time::Duration;

fn take_requests<const N: usize>(prompts: &mut mpsc::UnboundedReceiver<Prompt>) -> [Prompt; N] {
    let requests = std::array::from_fn(|_| prompts.try_recv().unwrap());
    assert!(
        prompts.try_recv().is_err(),
        "unexpected extra model request"
    );
    requests
}

fn completed(outcome: RoundOutcome) -> String {
    match outcome {
        RoundOutcome::Completed(reply) => reply,
        RoundOutcome::Failed(error) => panic!("unexpected round failure: {error}"),
        RoundOutcome::Cancelled => panic!("unexpected cancellation"),
    }
}

enum Candidate {
    Valid,
    Empty,
    Whitespace,
    SameSize,
    Larger,
    ToolCall,
    ModelFailure,
}

impl Candidate {
    fn response(&self, model: &RecordingModel, before: &Prompt) -> Result<ModelResponse> {
        let text = match self {
            Self::Valid => "merged".to_owned(),
            Self::Empty => String::new(),
            Self::Whitespace => " \n\t ".to_owned(),
            Self::SameSize | Self::Larger => {
                // Measure the space freed by replacing the previous summary and one dialogue.
                let mut after = before.clone();
                after.summary = Some(String::new());
                after.history = Arc::new(before.history[2..].to_vec());
                let freed =
                    model.estimate_input_tokens(before)? - model.estimate_input_tokens(&after)?;
                "x".repeat(freed + usize::from(matches!(self, Self::Larger)))
            }
            Self::ToolCall => {
                return Ok(ModelResponse::ToolCalls(
                    ToolCall {
                        id: "forbidden".into(),
                        name: "echo".into(),
                        arguments: r#"{"text":"not a summary"}"#.into(),
                        assistant_text: None,
                    }
                    .into(),
                ));
            }
            Self::ModelFailure => return Err(HarnessError::ModelHttp { status: 503 }),
        };
        Ok(ModelResponse::FinalText(text))
    }
}

async fn queued_follow_up(candidate: Candidate) {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let mut settings = SessionSettings::new(directory.path().to_path_buf());
    settings.instructions = Some("Keep the API stable.".into());
    let (release, pending) = oneshot::channel();
    let (model, mut prompts) = model(vec![
        text("a"),
        text("b"),
        text("c"),
        text("original"),
        text("d"),
        Response::Deferred(pending),
        text("e"),
        text("f"),
    ]);
    let mut handle = SessionHandle::new(store.clone(), settings, |_| Ok(model.clone()))
        .await
        .unwrap();
    let session_id = handle.session_id();
    seed_summary(&mut handle).await;
    let previous = saved_summary(directory.path());
    assert_eq!(previous, (1, "original".into()));
    let [_, _, _, _, mut before] = take_requests(&mut prompts);
    Arc::make_mut(&mut before.history).push(HistoryItem::Assistant("d".into()));

    let compact_id = handle.submit_op(Op::Compact).await.unwrap().unwrap();
    let request = prompts.recv().await.unwrap();
    assert!(request.tools.is_empty());
    assert_eq!(request.summary, before.summary);
    let items: Vec<HistoryItem> = serde_json::from_str(source(&request)).unwrap();
    assert_eq!(
        items,
        [
            HistoryItem::User(seed_question("second")),
            HistoryItem::Assistant("b".into())
        ]
    );
    let queued = handle.submit_round("fifth".into()).await.unwrap().unwrap();
    assert!(prompts.try_recv().is_err());
    assert_eq!(saved_summary(directory.path()), previous);
    assert!(release.send(candidate.response(&model, &before)).is_ok());

    let result = outcome(&mut handle, &compact_id).await;
    let mut expected = before.history.as_ref().clone();
    let summary = match candidate {
        Candidate::Valid => {
            assert!(matches!(result, RoundOutcome::Completed(_)));
            expected.drain(..2);
            (2, "merged".to_owned())
        }
        Candidate::ModelFailure => {
            assert!(matches!(
                result,
                RoundOutcome::Failed(HarnessError::ModelHttp { status: 503 })
            ));
            previous
        }
        _ => {
            assert!(matches!(
                result,
                RoundOutcome::Failed(HarnessError::InvalidSummary(_))
            ));
            previous
        }
    };
    assert_eq!(saved_summary(directory.path()), summary);
    assert_eq!(completed(outcome(&mut handle, &queued).await), "e");
    let [next] = take_requests(&mut prompts);
    expected.push(HistoryItem::User("fifth".into()));
    assert_eq!(next.summary.as_ref(), Some(&summary.1));
    assert_eq!(*next.history, expected);
    assert_eq!(next.instructions, before.instructions);
    assert_eq!(
        serde_json::to_value(next.tools).unwrap(),
        serde_json::to_value(before.tools).unwrap()
    );
    handle.join_with_events(|_| {}).await.unwrap();

    let db = Connection::open(directory.path().join("sessions.sqlite3")).unwrap();
    let calls: i64 = db
        .query_row("SELECT count(*) FROM tool_invocations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(calls, 0);
    let mut resumed = SessionHandle::get(store, session_id, |_| Ok(model))
        .await
        .unwrap();
    let transcript = resumed.take_resume_transcript();
    assert_eq!(
        transcript
            .into_iter()
            .map(|turn| (turn.prompt, turn.reply))
            .collect::<Vec<_>>(),
        [
            (seed_question("first"), "a".into()),
            (seed_question("second"), "b".into()),
            (seed_question("third"), "c".into()),
            ("fourth".into(), "d".into()),
            ("fifth".into(), "e".into())
        ]
    );
    assert_eq!(completed(ask(&mut resumed, "sixth").await), "f");
    expected.extend([
        HistoryItem::Assistant("e".into()),
        HistoryItem::User("sixth".into()),
    ]);
    let [restored] = take_requests(&mut prompts);
    assert_eq!(restored.summary, Some(summary.1));
    assert_eq!(*restored.history, expected);
    resumed.join_with_events(|_| {}).await.unwrap();
}

macro_rules! queued_case {
    ($name:ident, $case:ident) => {
        #[tokio::test]
        async fn $name() {
            tokio::time::timeout(Duration::from_secs(5), queued_follow_up(Candidate::$case))
                .await
                .expect("compact and queued follow-up stalled");
        }
    };
}

queued_case!(queued_round_uses_committed_summary, Valid);
queued_case!(empty_summary_keeps_previous_context, Empty);
queued_case!(whitespace_summary_keeps_previous_context, Whitespace);
queued_case!(equal_cost_summary_keeps_previous_context, SameSize);
queued_case!(larger_summary_keeps_previous_context, Larger);
queued_case!(summary_tool_call_is_never_dispatched, ToolCall);
queued_case!(summary_request_failure_keeps_previous_context, ModelFailure);

fn limited_settings(directory: &Path) -> SessionSettings {
    let mut settings = SessionSettings::new(directory.to_path_buf());
    settings.tools.allowed_tools = Some(vec![]);
    // Leave 3,000 tokens for chat input and 1,500 for summary input.
    settings.context = ContextLimits {
        window_tokens: 5_000,
        reply_tokens: 2_000,
        summary_tokens: 3_500,
        safety_margin: 0,
        keep_recent_rounds: 2,
    };
    settings
}

#[tokio::test]
async fn retry_at_the_exact_chat_limit_excludes_the_rejected_input_after_compaction() {
    let directory = tempfile::tempdir().unwrap();
    let settings = limited_settings(directory.path());
    let (model, mut prompts) = model(vec![
        text("a"),
        text("b"),
        text("c"),
        text("original"),
        text("d"),
        text("accepted"),
    ]);
    let mut handle = SessionHandle::new(SessionStore::in_memory(), settings, |_| Ok(model.clone()))
        .await
        .unwrap();
    seed_summary(&mut handle).await;
    let [_, _, _, _, mut expected] = take_requests(&mut prompts);
    assert_eq!(expected.summary.as_deref(), Some("original"));
    Arc::make_mut(&mut expected.history).extend([
        HistoryItem::Assistant("d".into()),
        HistoryItem::User(String::new()),
    ]);
    // One unescaped ASCII byte costs one unit in the recording model's estimator.
    let exact = "x".repeat(3_000 - model.estimate_input_tokens(&expected).unwrap());
    assert!(matches!(
        ask(&mut handle, &format!("{exact}x")).await,
        RoundOutcome::Failed(HarnessError::ContextBudgetExceeded {
            estimated: 3_001,
            limit: 3_000,
            before_first_sample: true,
        })
    ));
    assert!(prompts.try_recv().is_err());
    assert_eq!(completed(ask(&mut handle, &exact).await), "accepted");
    let [retry] = take_requests(&mut prompts);
    *Arc::make_mut(&mut expected.history).last_mut().unwrap() = HistoryItem::User(exact);
    assert_eq!(retry.history, expected.history);
    assert_eq!(retry.summary, expected.summary);
    assert_eq!(model.estimate_input_tokens(&retry).unwrap(), 3_000);
    handle.join_with_events(|_| {}).await.unwrap();
}

#[tokio::test]
async fn protected_and_rejected_rounds_alone_do_not_trigger_another_summary() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let (model, mut prompts) = model(vec![
        text("a"),
        text("b"),
        text("c"),
        text("original"),
        text("d"),
    ]);
    let mut handle = SessionHandle::new(store, limited_settings(directory.path()), |_| Ok(model))
        .await
        .unwrap();
    assert!(completed(compact(&mut handle).await).contains("No older dialogue"));
    assert!(prompts.try_recv().is_err());

    completed(ask(&mut handle, "first").await);
    assert!(matches!(
        ask(&mut handle, &"rejected".repeat(500)).await,
        RoundOutcome::Failed(HarnessError::ContextBudgetExceeded {
            before_first_sample: true,
            ..
        })
    ));
    for question in ["second", "third"] {
        completed(ask(&mut handle, question).await);
    }
    completed(compact(&mut handle).await);
    let [_, _, _, request] = take_requests(&mut prompts);
    assert!(source(&request).contains("first"));
    assert!(!source(&request).contains("rejected"));
    let previous = saved_summary(directory.path());
    assert_eq!(previous, (2, "original".into()));

    assert!(completed(compact(&mut handle).await).contains("No older dialogue"));
    assert!(prompts.try_recv().is_err());
    assert_eq!(saved_summary(directory.path()), previous);
    completed(ask(&mut handle, "fourth").await);
    let next = prompts.try_recv().unwrap();
    assert_eq!(next.summary, Some(previous.1));
    assert_eq!(
        next.history.as_slice(),
        [
            HistoryItem::User("second".into()),
            HistoryItem::Assistant("b".into()),
            HistoryItem::User("third".into()),
            HistoryItem::Assistant("c".into()),
            HistoryItem::User("fourth".into()),
        ]
    );
    handle.join_with_events(|_| {}).await.unwrap();
}

#[tokio::test]
async fn oversized_oldest_dialogue_cannot_be_split_or_skipped_for_a_smaller_one() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let (model, mut prompts) = model(vec![
        text("a"),
        text("b"),
        text("c"),
        text("original"),
        text("d"),
        text("e"),
        text("f"),
    ]);
    let mut handle = SessionHandle::new(store.clone(), limited_settings(directory.path()), |_| {
        Ok(model.clone())
    })
    .await
    .unwrap();
    let session_id = handle.session_id();
    let large = "x".repeat(1_700);
    for question in ["first", &large, "third"] {
        completed(ask(&mut handle, question).await);
    }
    completed(compact(&mut handle).await);
    let previous = saved_summary(directory.path());
    for question in ["fourth", "fifth"] {
        completed(ask(&mut handle, question).await);
    }
    let [_, _, _, _, _, last] = take_requests(&mut prompts);
    assert_eq!(last.history[0], HistoryItem::User(large));
    assert!(matches!(
        compact(&mut handle).await,
        RoundOutcome::Failed(HarnessError::CompactInputTooLarge)
    ));
    assert!(prompts.try_recv().is_err());
    assert_eq!(saved_summary(directory.path()), previous);
    handle.join_with_events(|_| {}).await.unwrap();

    let mut resumed = SessionHandle::get(store, session_id, |_| Ok(model))
        .await
        .unwrap();
    completed(ask(&mut resumed, "sixth").await);
    let next = prompts.try_recv().unwrap();
    let mut expected = last.history.as_ref().clone();
    expected.extend([
        HistoryItem::Assistant("e".into()),
        HistoryItem::User("sixth".into()),
    ]);
    assert_eq!(next.summary, Some(previous.1));
    assert_eq!(*next.history, expected);
    resumed.join_with_events(|_| {}).await.unwrap();
}

#[tokio::test]
async fn over_budget_compaction_distinguishes_remaining_history_from_protected_rounds() {
    let directory = tempfile::tempdir().unwrap();
    let store = SessionStore::new(directory.path().to_path_buf());
    let (model, mut prompts) = model(vec![
        text("a"),
        text("b"),
        text("c"),
        text(&"d".repeat(2_000)),
        text("first summary"),
        text("merged"),
    ]);
    let mut handle = SessionHandle::new(store.clone(), limited_settings(directory.path()), |_| {
        Ok(model.clone())
    })
    .await
    .unwrap();
    let session_id = handle.session_id();
    // Each older dialogue fits individually. The final reply alone pushes the
    // two protected dialogues over the chat limit, even after both compactions.
    let questions = [
        "A".repeat(600),
        "B".repeat(600),
        "C".repeat(550),
        "D".repeat(550),
    ];
    for question in &questions {
        completed(ask(&mut handle, question).await);
        prompts.try_recv().unwrap();
    }
    for (index, advice, summary) in [
        (0, "Try /compact again", "first summary"),
        (1, "shorter input or a new session", "merged"),
    ] {
        let reply = completed(compact(&mut handle).await);
        assert!(
            reply.contains("still over budget") && reply.contains(advice),
            "{reply}"
        );
        let request = prompts.try_recv().unwrap();
        assert_eq!(
            request.summary.as_deref(),
            (index == 1).then_some("first summary")
        );
        let items: Vec<HistoryItem> = serde_json::from_str(source(&request)).unwrap();
        assert_eq!(
            items,
            [
                HistoryItem::User(questions[index].clone()),
                HistoryItem::Assistant(["a", "b"][index].into()),
            ]
        );
        assert_eq!(
            saved_summary(directory.path()),
            (index as i64 + 1, summary.into())
        );
        assert!(matches!(ask(&mut handle, "?").await, RoundOutcome::Failed(
            HarnessError::ContextBudgetExceeded { estimated, limit: 3_000, before_first_sample: true }
        ) if estimated > 3_000));
        assert!(prompts.try_recv().is_err());
    }
    handle.join_with_events(|_| {}).await.unwrap();

    let mut resumed = SessionHandle::get(store, session_id, |_| Ok(model))
        .await
        .unwrap();
    assert_eq!(
        resumed
            .take_resume_transcript()
            .into_iter()
            .map(|turn| turn.prompt)
            .collect::<Vec<_>>(),
        questions
    );
    assert!(completed(compact(&mut resumed).await).contains("No older dialogue"));
    assert!(matches!(
        ask(&mut resumed, "?").await,
        RoundOutcome::Failed(HarnessError::ContextBudgetExceeded {
            before_first_sample: true,
            ..
        })
    ));
    assert_eq!(saved_summary(directory.path()), (2, "merged".into()));
    assert!(prompts.try_recv().is_err());
    resumed.join_with_events(|_| {}).await.unwrap();
}
