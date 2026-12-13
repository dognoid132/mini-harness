#[cfg(unix)]
mod apply_patch;
mod echo;
#[cfg(target_os = "macos")]
mod exec_command;
mod execution;
mod json_schema;
#[cfg(unix)]
mod workspace;

pub use echo::EchoTool;
pub use execution::ToolExecutionContext;
pub(crate) use execution::ToolScope;
pub use json_schema::JsonSchema;

use std::{
    collections::{BTreeMap, btree_map::Entry},
    future::Future,
    pin::Pin,
};

use crate::{
    HarnessError, Result, SessionSettings,
    model::{ToolCall, ToolDefinition},
};

pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

#[cfg(unix)]
impl ToolOutput {
    fn error(error: impl std::fmt::Display) -> Self {
        Self {
            text: error.to_string(),
            is_error: true,
        }
    }
}

const EXEC_COMMAND: &str = "exec_command";
const APPLY_PATCH: &str = "apply_patch";

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = ToolOutput> + Send + 'a>>;

pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        context: &'a ToolExecutionContext,
    ) -> ToolFuture<'a>;
}

struct RegisteredTool {
    definition: ToolDefinition,
    handler: Box<dyn Tool>,
}

#[derive(Default)]
pub struct ToolRegistry {
    entries: BTreeMap<String, RegisteredTool>,
}

impl ToolRegistry {
    pub fn register(&mut self, tool: impl Tool + 'static) -> Result<()> {
        let definition = tool.definition();
        let name = definition.name.clone();
        let Entry::Vacant(entry) = self.entries.entry(name) else {
            return Err(HarnessError::DuplicateToolName {
                name: definition.name,
            });
        };
        if let Err(reason) = definition.parameters.validate_parameters() {
            return Err(HarnessError::InvalidToolSchema {
                name: definition.name,
                reason,
            });
        }
        entry.insert(RegisteredTool {
            definition,
            handler: Box::new(tool),
        });
        Ok(())
    }

    fn builtins(settings: &SessionSettings) -> Result<Self> {
        let mut registry = Self::default();
        if settings.tools.allows(EchoTool::NAME) {
            registry.register(EchoTool)?;
        }
        let exec = settings.tools.explicitly_allows(EXEC_COMMAND);
        let patch = settings.tools.explicitly_allows(APPLY_PATCH);
        if exec && !cfg!(target_os = "macos") {
            return Err(HarnessError::UnsupportedToolPlatform { name: EXEC_COMMAND });
        }
        if patch && !cfg!(unix) {
            return Err(HarnessError::UnsupportedToolPlatform { name: APPLY_PATCH });
        }

        #[cfg(unix)]
        if exec || patch {
            let workspace = std::sync::Arc::new(workspace::Workspace::open(&settings.workspace)?);
            #[cfg(target_os = "macos")]
            if exec {
                exec_command::ExecCommand::ensure_available()?;
                registry.register(exec_command::ExecCommand {
                    workspace: std::sync::Arc::clone(&workspace),
                })?;
            }
            if patch {
                registry.register(apply_patch::ApplyPatch { workspace })?;
            }
        }

        if let Some(name) = settings
            .tools
            .allowed_tools
            .iter()
            .flatten()
            .find(|name| !registry.entries.contains_key(name.as_str()))
        {
            return Err(HarnessError::UnknownConfiguredTool { name: name.clone() });
        }
        Ok(registry)
    }

    fn handler(&self, name: &str) -> Option<&dyn Tool> {
        self.entries.get(name).map(|entry| entry.handler.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolSettings {
    pub supports_tool_calls: bool,
    /// When unset, only tools that permit default exposure are enabled.
    pub allowed_tools: Option<Vec<String>>,
}

impl ToolSettings {
    fn explicitly_allows(&self, name: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_some_and(|allowed| allowed.iter().any(|tool| tool == name))
    }

    fn allows(&self, name: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_none_or(|allowed| allowed.iter().any(|tool| tool == name))
    }
}

pub(crate) struct ToolSetup {
    registry: ToolRegistry,
    settings: ToolSettings,
}

impl ToolSetup {
    pub(crate) fn new(registry: ToolRegistry, settings: ToolSettings) -> Self {
        Self { registry, settings }
    }

    pub(crate) fn builtins(settings: &SessionSettings) -> Result<Self> {
        Ok(Self::new(
            ToolRegistry::builtins(settings)?,
            settings.tools.clone(),
        ))
    }

    pub(crate) fn build_router(&self, model_supports_tools: bool) -> ToolRouter<'_> {
        let mut declarations = BTreeMap::new();
        if self.settings.supports_tool_calls && model_supports_tools {
            declarations.extend(
                self.registry
                    .entries
                    .iter()
                    .filter(|(name, _)| self.settings.allows(name))
                    .map(|(name, entry)| (name.as_str(), &entry.definition)),
            );
        }
        ToolRouter {
            registry: &self.registry,
            declarations,
        }
    }
}

pub(crate) struct ToolRouter<'a> {
    registry: &'a ToolRegistry,
    declarations: BTreeMap<&'a str, &'a ToolDefinition>,
}

impl ToolRouter<'_> {
    pub(crate) fn definitions(&self) -> Vec<ToolDefinition> {
        self.declarations.values().copied().cloned().collect()
    }

    pub(crate) fn handler(&self, name: &str) -> Option<&dyn Tool> {
        if !self.declarations.contains_key(name) {
            return None;
        }
        self.registry.handler(name)
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod workspace_tests;
