use std::{future::Future, pin::Pin};

use crate::{
    HarnessError, Result,
    model::{ToolCall, ToolDefinition},
};

pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = ToolOutput> + Send + 'a>>;

pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
    fn execute<'a>(&'a self, call: &'a ToolCall) -> ToolFuture<'a>;
}

struct RegisteredTool {
    definition: ToolDefinition,
    handler: Box<dyn Tool>,
}

#[derive(Default)]
pub struct ToolCatalog {
    entries: Vec<RegisteredTool>,
}

impl ToolCatalog {
    pub fn register(&mut self, tool: impl Tool + 'static) -> Result<()> {
        let definition = tool.definition();
        if self
            .entries
            .iter()
            .any(|entry| entry.definition.name == definition.name)
        {
            return Err(HarnessError::DuplicateToolName {
                name: definition.name,
            });
        }
        self.entries.push(RegisteredTool {
            definition,
            handler: Box::new(tool),
        });
        Ok(())
    }
}

pub struct ToolSettings {
    pub supports_tool_calls: bool,
    /// When unset, all tools in the catalog are allowed.
    pub allowed_tools: Option<Vec<String>>,
}

pub struct ToolSetup {
    catalog: ToolCatalog,
    settings: ToolSettings,
}

impl ToolSetup {
    pub fn new(catalog: ToolCatalog, settings: ToolSettings) -> Self {
        Self { catalog, settings }
    }

    pub(crate) fn build_router(&self) -> ToolRouter<'_> {
        let entries = self
            .catalog
            .entries
            .iter()
            .filter(|entry| {
                self.settings.supports_tool_calls
                    && self
                        .settings
                        .allowed_tools
                        .as_ref()
                        .is_none_or(|allowed| allowed.contains(&entry.definition.name))
            })
            .collect();
        let registry = ToolRegistry { entries };
        let declarations = registry
            .entries
            .iter()
            .map(|entry| &entry.definition)
            .collect();
        ToolRouter {
            registry,
            declarations,
        }
    }
}

struct ToolRegistry<'a> {
    entries: Vec<&'a RegisteredTool>,
}

impl ToolRegistry<'_> {
    fn handler(&self, name: &str) -> Option<&dyn Tool> {
        self.entries
            .iter()
            .find(|entry| entry.definition.name == name)
            .map(|entry| entry.handler.as_ref())
    }
}

pub(crate) struct ToolRouter<'a> {
    registry: ToolRegistry<'a>,
    declarations: Vec<&'a ToolDefinition>,
}

impl ToolRouter<'_> {
    pub(crate) fn definitions(&self) -> Vec<ToolDefinition> {
        self.declarations.iter().copied().cloned().collect()
    }

    pub(crate) async fn execute(&self, call: &ToolCall) -> ToolOutput {
        if self.declarations.iter().any(|tool| tool.name == call.name)
            && let Some(handler) = self.registry.handler(&call.name)
        {
            return handler.execute(call).await;
        }
        ToolOutput {
            text: format!("unknown tool: {}", call.name),
            is_error: true,
        }
    }
}

pub struct EchoTool;

impl Tool for EchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".to_owned(),
            description: "Return the provided text unchanged.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
            }),
        }
    }

    fn execute<'a>(&'a self, call: &'a ToolCall) -> ToolFuture<'a> {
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

#[cfg(test)]
mod tests;
