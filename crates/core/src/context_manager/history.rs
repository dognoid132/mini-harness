use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryItem {
    User(String),
    Assistant(String),
    ToolCall(ToolCall),
    ToolCallBatch(ToolBatch),
    ToolResult {
        call_id: String,
        text: String,
        is_error: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub assistant_text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolBatch {
    pub assistant_text: Option<String>,
    pub calls: Vec<ToolCall>,
}

impl From<ToolCall> for ToolBatch {
    fn from(mut call: ToolCall) -> Self {
        Self {
            assistant_text: call.assistant_text.take(),
            calls: vec![call],
        }
    }
}

#[derive(Clone)]
pub(crate) struct Dialogue {
    pub(crate) sequence: i64,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) completed: bool,
    pub(crate) input_rejected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) text: String,
    pub(crate) through_round: i64,
}

pub(crate) struct SummaryCandidate {
    pub(crate) summary: Summary,
    pub(crate) previous_through: Option<i64>,
    pub(crate) source_round: i64,
}

#[derive(Default)]
pub(crate) struct HistoryUpdate {
    pub(crate) sequence: Option<i64>,
    pub(crate) items: Vec<HistoryItem>,
    pub(crate) completed: bool,
    pub(crate) input_rejected: bool,
    pub(crate) summary: Option<Summary>,
}

#[derive(Clone, Default)]
pub(crate) struct ContextSnapshot {
    pub(crate) items: Arc<Vec<HistoryItem>>,
    pub(crate) dialogues: Arc<Vec<Dialogue>>,
    pub(crate) summary: Option<Summary>,
}

pub(crate) struct ContextManager {
    snapshot: ContextSnapshot,
    previous_round_cancelled: bool,
}

impl ContextManager {
    pub(crate) fn restore(history: super::RestoredHistory, summary: Option<Summary>) -> Self {
        Self {
            snapshot: ContextSnapshot {
                items: Arc::new(history.items),
                dialogues: Arc::new(history.dialogues),
                summary,
            },
            previous_round_cancelled: history.previous_round_cancelled,
        }
    }

    pub(crate) fn apply(&mut self, update: HistoryUpdate) {
        let snapshot = &mut self.snapshot;
        if let Some(sequence) = update.sequence {
            let start = snapshot.items.len();
            let dialogues = Arc::make_mut(&mut snapshot.dialogues);
            if !update.items.is_empty() {
                Arc::make_mut(&mut snapshot.items).extend(update.items);
                let end = snapshot.items.len();
                match dialogues.last_mut() {
                    Some(last) if last.sequence == sequence => last.end = end,
                    _ => dialogues.push(Dialogue {
                        sequence,
                        start,
                        end,
                        completed: false,
                        input_rejected: false,
                    }),
                }
            }
            if let Some(last) = dialogues
                .last_mut()
                .filter(|last| last.sequence == sequence)
            {
                last.completed = update.completed;
                last.input_rejected = update.input_rejected;
            }
        }
        if let Some(summary) = update.summary {
            snapshot.summary = Some(summary);
        }
    }

    pub(crate) fn instructions_for_next_dialogue(
        &mut self,
        instructions: Option<&str>,
    ) -> Option<String> {
        const NOTICE: &str = "上一轮已取消。";
        if !std::mem::take(&mut self.previous_round_cancelled) {
            return instructions.map(str::to_owned);
        }
        Some(match instructions {
            Some(instructions) if !instructions.is_empty() => format!("{instructions}\n\n{NOTICE}"),
            _ => NOTICE.to_owned(),
        })
    }

    pub(crate) fn snapshot(&self) -> ContextSnapshot {
        self.snapshot.clone()
    }
}
