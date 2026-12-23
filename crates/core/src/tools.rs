#[cfg(unix)]
mod apply_patch;
mod echo;
#[cfg(target_os = "macos")]
mod exec_command;
mod execution;
mod json_schema;
mod tool_search;
#[cfg(unix)]
pub(crate) mod workspace;

pub use echo::EchoTool;
pub use execution::ToolExecutionContext;
pub(crate) use execution::ToolScope;
pub use json_schema::JsonSchema;

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use crate::{
    HarnessError, Result, SessionSettings,
    model::{ToolCall, ToolDefinition},
};

pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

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
    fn timeout(&self) -> Option<Duration> {
        None
    }

    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        context: &'a ToolExecutionContext,
    ) -> ToolFuture<'a>;
}

#[derive(PartialEq, Eq)]
enum ToolExposure {
    Direct,
    Deferred,
}

enum RegisteredHandler {
    Tool(Box<dyn Tool>),
    Search,
}

struct RegisteredTool {
    definition: ToolDefinition,
    handler: RegisteredHandler,
    exposure: ToolExposure,
}

#[derive(Default)]
pub struct ToolRegistry {
    entries: BTreeMap<String, RegisteredTool>,
}

impl ToolRegistry {
    pub fn register(&mut self, tool: impl Tool + 'static) -> Result<()> {
        self.register_with_exposure(tool, ToolExposure::Direct)
    }

    fn register_with_exposure(
        &mut self,
        tool: impl Tool + 'static,
        exposure: ToolExposure,
    ) -> Result<()> {
        self.insert(
            tool.definition(),
            RegisteredHandler::Tool(Box::new(tool)),
            exposure,
        )
    }

    fn insert(
        &mut self,
        definition: ToolDefinition,
        handler: RegisteredHandler,
        exposure: ToolExposure,
    ) -> Result<()> {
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
            handler,
            exposure,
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
                let runtime = crate::exec::ExecRuntime::new(&workspace.root, &settings.exec)?;
                registry.register(exec_command::ExecCommand { runtime })?;
            }
            if patch {
                registry.register_with_exposure(
                    apply_patch::ApplyPatch { workspace },
                    ToolExposure::Deferred,
                )?;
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
        if registry
            .entries
            .values()
            .any(|entry| entry.exposure == ToolExposure::Deferred)
        {
            registry.insert(
                tool_search::definition(),
                RegisteredHandler::Search,
                ToolExposure::Direct,
            )?;
        }
        Ok(registry)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolMode {
    #[default]
    Direct,
    OnDemand,
}

impl std::fmt::Display for ToolMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Direct => "direct",
            Self::OnDemand => "on-demand",
        })
    }
}

impl std::str::FromStr for ToolMode {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "direct" => Ok(Self::Direct),
            "on-demand" => Ok(Self::OnDemand),
            _ => Err("tool mode must be direct or on-demand"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolSettings {
    pub supports_tool_calls: bool,
    #[serde(default)]
    pub mode: ToolMode,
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
    registry: Arc<ToolRegistry>,
    settings: ToolSettings,
}

impl ToolSetup {
    pub(crate) fn new(registry: ToolRegistry, settings: ToolSettings) -> Self {
        Self {
            registry: Arc::new(registry),
            settings,
        }
    }

    pub(crate) fn with_mode(&self, mode: ToolMode) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            settings: ToolSettings {
                mode,
                ..self.settings.clone()
            },
        }
    }

    pub(crate) fn builtins(settings: &SessionSettings) -> Result<Self> {
        Ok(Self::new(
            ToolRegistry::builtins(settings)?,
            settings.tools.clone(),
        ))
    }

    pub(crate) fn build_router(
        &self,
        model_supports_tools: bool,
        discovered: &BTreeSet<String>,
    ) -> ToolRouter<'_> {
        let mut visible = BTreeMap::new();
        let mut candidates = Vec::new();
        if self.settings.supports_tool_calls && model_supports_tools {
            let on_demand = self.settings.mode == ToolMode::OnDemand;
            for (name, entry) in &self.registry.entries {
                if matches!(entry.handler, RegisteredHandler::Search) || !self.settings.allows(name)
                {
                    continue;
                }
                if on_demand && entry.exposure == ToolExposure::Deferred {
                    candidates.push(&entry.definition);
                    if !discovered.contains(name) {
                        continue;
                    }
                }
                visible.insert(name.as_str(), entry);
            }
            if !candidates.is_empty()
                && let Some(search) = self.registry.entries.get(tool_search::NAME)
            {
                visible.insert(tool_search::NAME, search);
            }
        }
        ToolRouter {
            visible,
            candidates,
        }
    }
}

pub(crate) struct ToolRouter<'a> {
    visible: BTreeMap<&'a str, &'a RegisteredTool>,
    candidates: Vec<&'a ToolDefinition>,
}

impl ToolRouter<'_> {
    pub(crate) fn definitions(&self) -> Vec<ToolDefinition> {
        self.visible
            .values()
            .map(|entry| entry.definition.clone())
            .collect()
    }

    pub(crate) fn handler(&self, name: &str) -> Option<RoutedTool<'_>> {
        match &self.visible.get(name)?.handler {
            RegisteredHandler::Tool(handler) => Some(RoutedTool::Tool(handler.as_ref())),
            RegisteredHandler::Search => Some(RoutedTool::Search(&self.candidates)),
        }
    }
}

pub(crate) enum RoutedTool<'a> {
    Tool(&'a dyn Tool),
    Search(&'a [&'a ToolDefinition]),
}

pub(crate) struct InvocationOutput {
    pub(crate) output: ToolOutput,
    pub(crate) discovered: Vec<String>,
}

impl RoutedTool<'_> {
    pub(crate) fn timeout(&self) -> Option<Duration> {
        match self {
            Self::Tool(handler) => handler.timeout(),
            Self::Search(_) => None,
        }
    }

    pub(crate) async fn execute(
        &self,
        call: &ToolCall,
        context: &ToolExecutionContext,
    ) -> InvocationOutput {
        match self {
            Self::Tool(handler) => InvocationOutput {
                output: handler.execute(call, context).await,
                discovered: Vec::new(),
            },
            Self::Search(candidates) => tool_search::execute(&call.arguments, candidates),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod workspace_tests;

#[cfg(all(test, unix))]
mod discovery_tests;
