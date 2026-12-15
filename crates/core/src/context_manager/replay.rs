use crate::{HarnessError, Result, RoundId};

use super::{Dialogue, HistoryItem, RoundInterruption};

#[derive(Debug, PartialEq, Eq)]
pub struct ConversationTurn {
    pub id: RoundId,
    pub prompt: String,
    pub reply: String,
}

#[derive(Clone, Copy)]
pub(crate) enum SavedRoundStatus {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl TryFrom<&str> for SavedRoundStatus {
    type Error = HarnessError;

    fn try_from(status: &str) -> Result<Self> {
        match status {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            "failed" => Ok(Self::Failed),
            _ => Err(HarnessError::InvalidSessionRecord("unknown round status")),
        }
    }
}

#[derive(Default)]
pub(crate) struct RestoredHistory {
    pub(crate) items: Vec<HistoryItem>,
    pub(crate) dialogues: Vec<Dialogue>,
    pub(crate) transcript: Vec<ConversationTurn>,
}

impl RestoredHistory {
    pub(crate) fn append_dialogue(
        &mut self,
        id: RoundId,
        sequence: i64,
        input_rejected: bool,
        status: SavedRoundStatus,
        items: Vec<HistoryItem>,
    ) -> Result<()> {
        if matches!(status, SavedRoundStatus::Queued) {
            return Ok(());
        }
        if matches!(status, SavedRoundStatus::Completed) {
            let (Some(HistoryItem::User(prompt)), Some(HistoryItem::Assistant(reply))) =
                (items.first(), items.last())
            else {
                return Err(HarnessError::InvalidSessionRecord(
                    "completed dialogue is missing its input or reply",
                ));
            };
            self.transcript.push(ConversationTurn {
                id,
                prompt: prompt.clone(),
                reply: reply.clone(),
            });
        }

        let start = self.items.len();
        let mut items = items.into_iter().peekable();
        while let Some(item) = items.next() {
            match &item {
                HistoryItem::User(_)
                | HistoryItem::Assistant(_)
                | HistoryItem::RoundInterrupted(_) => {
                    self.items.push(item);
                }
                HistoryItem::ToolCall(call) => {
                    let paired = items.next_if(|next| {
                        matches!(
                            next,
                            HistoryItem::ToolResult { call_id, .. } if *call_id == call.id
                        )
                    });
                    if let Some(result) = paired {
                        self.items.extend([item, result]);
                    }
                }
                HistoryItem::ToolCallBatch(batch) => {
                    let mut results = std::collections::HashMap::new();
                    while let Some(result) =
                        items.next_if(|item| matches!(item, HistoryItem::ToolResult { .. }))
                    {
                        if let HistoryItem::ToolResult { call_id, .. } = &result {
                            results.insert(call_id.clone(), result);
                        }
                    }
                    let mut projected = super::history::ToolBatch {
                        assistant_text: batch.assistant_text.clone(),
                        calls: Vec::new(),
                    };
                    let mut paired = Vec::new();
                    for call in &batch.calls {
                        if let Some(result) = results.remove(&call.id) {
                            projected.calls.push(call.clone());
                            paired.push(result);
                        }
                    }
                    if !projected.calls.is_empty() {
                        self.items.push(HistoryItem::ToolCallBatch(projected));
                        self.items.extend(paired);
                    }
                }
                HistoryItem::ToolResult { .. } => {}
            }
        }
        if matches!(status, SavedRoundStatus::Running) {
            self.items
                .push(HistoryItem::RoundInterrupted(RoundInterruption::Incomplete));
        }
        let end = self.items.len();
        if end > start {
            self.dialogues.push(Dialogue {
                sequence,
                start,
                end,
                completed: matches!(status, SavedRoundStatus::Completed),
                input_rejected,
            });
        }
        Ok(())
    }
}
