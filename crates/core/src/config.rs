use std::{path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{HarnessError, Result, tools::ToolSettings};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSettings {
    pub name: String,
    pub request_timeout: Duration,
}

impl ModelSettings {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(HarnessError::InvalidSessionSettings(
                "model name must not be empty",
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(HarnessError::InvalidSessionSettings(
                "model request timeout must be positive",
            ));
        }
        Ok(())
    }
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            name: "deepseek-flash".to_owned(),
            request_timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextLimits {
    pub window_tokens: usize,
    pub reply_tokens: usize,
    pub summary_tokens: usize,
    pub safety_margin: usize,
    pub keep_recent_rounds: usize,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            window_tokens: 32_768,
            reply_tokens: 2_048,
            summary_tokens: 1_024,
            safety_margin: 256,
            keep_recent_rounds: 2,
        }
    }
}

impl ContextLimits {
    pub(crate) fn input_limit(&self, output_tokens: usize, model_window: Option<usize>) -> usize {
        self.window_tokens
            .min(model_window.unwrap_or(usize::MAX))
            .saturating_sub(self.safety_margin)
            .saturating_sub(output_tokens)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionLimits {
    pub max_calls_per_step: usize,
    pub tool_timeout: Duration,
    pub cancel_grace: Duration,
    pub cleanup_timeout: Duration,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            max_calls_per_step: 8,
            tool_timeout: Duration::from_secs(30),
            cancel_grace: Duration::from_millis(250),
            cleanup_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSettings {
    pub workspace: PathBuf,
    pub instructions: Option<String>,
    pub model: ModelSettings,
    pub tools: ToolSettings,
    pub max_steps: usize,
    #[serde(default)]
    pub context: ContextLimits,
    #[serde(default)]
    pub execution: ExecutionLimits,
}

impl SessionSettings {
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            instructions: None,
            model: ModelSettings::default(),
            tools: ToolSettings {
                supports_tool_calls: true,
                mode: Default::default(),
                allowed_tools: None,
            },
            max_steps: 8,
            context: ContextLimits::default(),
            execution: ExecutionLimits::default(),
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if !self.workspace.is_absolute() {
            return Err(HarnessError::InvalidSessionSettings(
                "workspace must be an absolute path",
            ));
        }
        self.model.validate()?;
        if self.max_steps == 0 {
            return Err(HarnessError::InvalidSessionSettings(
                "step limit must be positive",
            ));
        }
        let limits = &self.context;
        if limits.reply_tokens == 0
            || limits.summary_tokens == 0
            || limits.keep_recent_rounds == 0
            || limits.input_limit(limits.reply_tokens.max(limits.summary_tokens), None) == 0
        {
            return Err(HarnessError::InvalidSessionSettings(
                "context limits must leave space for input, replies and summaries",
            ));
        }
        let execution = &self.execution;
        if execution.max_calls_per_step == 0
            || execution.tool_timeout.is_zero()
            || execution.cancel_grace.is_zero()
            || execution.cleanup_timeout.is_zero()
        {
            return Err(HarnessError::InvalidSessionSettings(
                "tool and cleanup limits must be positive",
            ));
        }
        Ok(())
    }
}
