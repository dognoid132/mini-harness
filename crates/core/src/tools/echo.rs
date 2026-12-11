use super::{JsonSchema, Tool, ToolExecutionContext, ToolFuture, ToolOutput};
use crate::model::{ToolCall, ToolDefinition};

pub struct EchoTool;

impl EchoTool {
    pub(super) const NAME: &'static str = "echo";
}

impl Tool for EchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: Self::NAME.to_owned(),
            description: "Return the provided text unchanged.".to_owned(),
            parameters: JsonSchema::object([("text", JsonSchema::String)], &["text"]),
        }
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        _context: &'a ToolExecutionContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            match serde_json::from_str::<EchoArguments>(&call.arguments) {
                Ok(args) => ToolOutput {
                    text: args.text,
                    is_error: false,
                },
                Err(_) => ToolOutput {
                    text: "echo expects a JSON object with a string text field".to_owned(),
                    is_error: true,
                },
            }
        })
    }
}

#[derive(serde::Deserialize)]
struct EchoArguments {
    text: String,
}
