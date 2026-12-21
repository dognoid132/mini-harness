use crate::{HarnessError, Result};

const FLASH: &str = "deepseek-flash";
const V4_PRO: &str = "deepseek-v4-pro";

#[derive(Clone, Copy)]
pub(super) enum DeepSeekModelId {
    Flash,
    V4Pro,
}

impl DeepSeekModelId {
    pub(super) fn parse(name: &str) -> Result<Self> {
        match name {
            FLASH => Ok(Self::Flash),
            V4_PRO => Ok(Self::V4Pro),
            _ => Err(HarnessError::UnsupportedModel {
                provider: "deepseek",
                name: name.to_owned(),
            }),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Flash => FLASH,
            Self::V4Pro => V4_PRO,
        }
    }

    pub(super) fn context_window_tokens(self) -> usize {
        match self {
            Self::Flash | Self::V4Pro => 1_000_000,
        }
    }

    pub(super) fn supports_tool_calls(self) -> bool {
        match self {
            Self::Flash | Self::V4Pro => true,
        }
    }
}
