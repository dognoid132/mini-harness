use super::*;

#[path = "extension_tests.rs"]
mod extension_tests;

impl ToolSetup {
    // Keep the production definitions, exposure and search index for recovery tests.
    pub(crate) fn with_test_handler(
        settings: &SessionSettings,
        handler: impl Tool + 'static,
    ) -> Result<Self> {
        let mut registry = ToolRegistry::builtins(settings)?;
        let name = handler.definition().name;
        registry
            .entries
            .get_mut(&name)
            .expect("enabled built-in")
            .handler = RegisteredHandler::Tool(Box::new(handler));
        Ok(Self::new(registry, settings.tools.clone()))
    }
}

#[test]
fn duplicate_tool_names_are_rejected_at_registration() {
    let mut registry = ToolRegistry::default();
    registry.register(EchoTool).unwrap();
    assert!(matches!(
        registry.register(EchoTool),
        Err(HarnessError::DuplicateToolName { name }) if name == "echo"
    ));
    assert_eq!(registry.entries.len(), 1);
}

#[test]
fn invalid_parameter_schemas_are_rejected_before_binding() {
    struct InvalidSchema(JsonSchema);

    impl Tool for InvalidSchema {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                parameters: self.0.clone(),
                ..EchoTool.definition()
            }
        }

        fn execute<'a>(
            &'a self,
            call: &'a ToolCall,
            context: &'a ToolExecutionContext,
        ) -> ToolFuture<'a> {
            EchoTool.execute(call, context)
        }
    }

    for schema in [
        JsonSchema::String,
        JsonSchema::object(
            [("nested", JsonSchema::object([], &["missing"]))],
            &["nested"],
        ),
        JsonSchema::object([("text", JsonSchema::String)], &["text", "text"]),
    ] {
        let mut registry = ToolRegistry::default();
        assert!(matches!(
            registry.register(InvalidSchema(schema)),
            Err(HarnessError::InvalidToolSchema { name, .. }) if name == "echo"
        ));
        assert!(!registry.entries.contains_key("echo"));
    }
}
