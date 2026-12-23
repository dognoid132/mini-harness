use std::time::Duration;

use super::{EXEC_COMMAND, JsonSchema, Tool, ToolExecutionContext, ToolFuture, ToolOutput};
use crate::{
    exec::ExecRuntime,
    model::{ToolCall, ToolDefinition},
};

pub(super) struct ExecCommand {
    pub(super) runtime: ExecRuntime,
}

impl Tool for ExecCommand {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: EXEC_COMMAND.to_owned(),
            description: if self.runtime.is_build() {
                "Run one offline macOS zsh command. Use git status/diff/log, cargo check --frozen or cargo test --frozen, and shell pipelines. Source and .git are read-only. Only private build and temporary files are writable. Dependencies must be cached. Use apply_patch for edits. workdir is relative to the workspace root."
            } else {
                "Run one non-interactive macOS zsh command in the read-only workspace. Use pwd, ls, find, grep, cat or shell pipelines to inspect files. workdir defaults to the workspace root and must be relative. Use apply_patch for edits."
            }.to_owned(),
            parameters: JsonSchema::object(
                [("cmd", JsonSchema::String), ("workdir", JsonSchema::String)],
                &["cmd"],
            ),
        }
    }

    fn timeout(&self) -> Option<Duration> {
        self.runtime.command_timeout()
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        context: &'a ToolExecutionContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let request = match serde_json::from_str(&call.arguments) {
                Ok(request) => request,
                Err(error) => return ToolOutput::error(error),
            };
            match self.runtime.execute(request, context).await {
                Ok(output) => ToolOutput {
                    is_error: output.exit_code != Some(0),
                    text: serde_json::to_string(&output).expect("serializing command output"),
                },
                Err(error) => ToolOutput::error(error),
            }
        })
    }
}
