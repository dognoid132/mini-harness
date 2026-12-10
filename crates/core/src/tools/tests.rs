use super::*;

#[test]
fn duplicate_tool_names_are_rejected_at_registration() {
    let mut catalog = ToolCatalog::default();
    catalog.register(EchoTool).unwrap();
    assert!(matches!(
        catalog.register(EchoTool),
        Err(HarnessError::DuplicateToolName { name }) if name == "echo"
    ));
    assert_eq!(catalog.entries.len(), 1);
}
