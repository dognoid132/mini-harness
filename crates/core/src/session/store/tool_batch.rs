use rusqlite::{Transaction, params};

use super::{ToolCompletion, append};
use crate::{
    HarnessError, Result, ToolCallOutcome, context_manager::HistoryItem, model::ToolBatch,
};

pub(super) fn register(
    tx: &Transaction<'_>,
    session: &str,
    round: &str,
    step: usize,
    batch: ToolBatch,
) -> Result<()> {
    let item = HistoryItem::ToolCallBatch(batch);
    let sequence = append(tx, session, round, &item)?;
    let HistoryItem::ToolCallBatch(batch) = item else {
        unreachable!("the inserted item is a tool batch");
    };
    for (ordinal, call) in batch.calls.iter().enumerate() {
        tx.execute(
            "INSERT INTO tool_invocations
             (round_id, step, ordinal, call_id, batch_sequence, status)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending')",
            params![
                round,
                sql_index(step)?,
                sql_index(ordinal)?,
                call.id,
                sequence
            ],
        )?;
    }
    Ok(())
}

pub(super) fn start(tx: &Transaction<'_>, round: &str, step: usize, call_id: &str) -> Result<()> {
    let updated = tx.execute(
        "UPDATE tool_invocations AS t SET status = 'running'
         WHERE round_id = ?1 AND step = ?2 AND call_id = ?3 AND status = 'pending'
         AND NOT EXISTS (
             SELECT 1 FROM tool_invocations AS earlier
             WHERE earlier.round_id = t.round_id AND earlier.step = t.step
               AND earlier.ordinal < t.ordinal AND earlier.result_sequence IS NULL
         )",
        params![round, sql_index(step)?, call_id],
    )?;
    if updated != 1 {
        return Err(HarnessError::InvalidSessionRecord(
            "tool call is not next in the batch",
        ));
    }
    Ok(())
}

pub(super) fn has_outstanding(tx: &Transaction<'_>, round: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM tool_invocations WHERE round_id = ?1 AND result_sequence IS NULL)",
        [round], |row| row.get(0),
    )?)
}

impl ToolCallOutcome {
    fn storage_status(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::NotStarted => "not_started",
        }
    }
}

pub(super) fn record_result(
    tx: &Transaction<'_>,
    session: &str,
    round: &str,
    completion: &ToolCompletion,
    text: String,
    previous_status: &str,
) -> Result<Vec<HistoryItem>> {
    let result = HistoryItem::ToolResult {
        call_id: completion.call_id.clone(),
        text,
        is_error: completion.outcome != ToolCallOutcome::Succeeded,
    };
    let sequence = append(tx, session, round, &result)?;
    let updated = tx.execute(
        "UPDATE tool_invocations AS t SET status = ?4, result_sequence = ?5
         WHERE round_id = ?1 AND step = ?2 AND call_id = ?3 AND status = ?6
           AND result_sequence IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM tool_invocations AS earlier
               WHERE earlier.round_id = t.round_id AND earlier.step = t.step
                 AND earlier.ordinal < t.ordinal AND earlier.result_sequence IS NULL
           )",
        params![
            round,
            sql_index(completion.step)?,
            completion.call_id,
            completion.outcome.storage_status(),
            sequence,
            previous_status
        ],
    )?;
    if updated != 1 {
        return Err(HarnessError::InvalidSessionRecord(
            "tool result does not match the pending invocation",
        ));
    }

    let unfinished: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM tool_invocations
                       WHERE round_id = ?1 AND step = ?2 AND result_sequence IS NULL)",
        params![round, sql_index(completion.step)?],
        |row| row.get(0),
    )?;
    if unfinished {
        return Ok(Vec::new());
    }

    // Publish the assistant message and results together, in provider order.
    let batch: String = tx.query_row(
        "SELECT history.payload FROM tool_invocations AS t JOIN history ON history.sequence = t.batch_sequence
         WHERE t.round_id = ?1 AND t.step = ?2 AND t.ordinal = 0",
        params![round, sql_index(completion.step)?],
        |row| row.get(0),
    )?;
    let mut visible = vec![serde_json::from_str(&batch)?];
    let mut query = tx.prepare(
        "SELECT history.payload FROM tool_invocations AS t JOIN history ON history.sequence = t.result_sequence
         WHERE t.round_id = ?1 AND t.step = ?2 ORDER BY t.ordinal",
    )?;
    let rows = query.query_map(params![round, sql_index(completion.step)?], |row| {
        row.get::<_, String>(0)
    })?;
    for row in rows {
        visible.push(serde_json::from_str(&row?)?);
    }
    Ok(visible)
}

pub(super) fn finish_remaining(
    tx: &Transaction<'_>,
    session: &str,
    round: &str,
    cancelled: bool,
) -> Result<(Vec<HistoryItem>, Vec<ToolCompletion>)> {
    let mut query = tx.prepare(
        "SELECT step, call_id, status FROM tool_invocations
         WHERE round_id = ?1 AND result_sequence IS NULL ORDER BY step, ordinal",
    )?;
    let open = query
        .query_map([round], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut visible = Vec::new();
    let mut completed = Vec::with_capacity(open.len());
    for (step, call_id, status) in open {
        let (outcome, text) = match (status.as_str(), cancelled) {
            ("pending", _) => (
                ToolCallOutcome::NotStarted,
                "tool was not started before the round ended",
            ),
            ("running", true) => (
                ToolCallOutcome::Cancelled,
                "tool execution ended before a result was saved (cancelled)",
            ),
            ("running", false) => (
                ToolCallOutcome::Failed,
                "tool execution ended before a result was saved (failed)",
            ),
            _ => {
                return Err(HarnessError::InvalidSessionRecord(
                    "invalid outstanding tool status",
                ));
            }
        };
        let step = usize::try_from(step)
            .map_err(|_| HarnessError::InvalidSessionRecord("invalid tool step"))?;
        let result = ToolCompletion {
            step,
            call_id,
            outcome,
        };
        visible.extend(record_result(
            tx,
            session,
            round,
            &result,
            text.to_owned(),
            &status,
        )?);
        completed.push(result);
    }
    Ok((visible, completed))
}

fn sql_index(value: usize) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| HarnessError::InvalidSessionRecord("tool index is out of range"))
}
