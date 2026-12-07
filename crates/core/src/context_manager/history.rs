use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryItem {
    User(String),
    Assistant(String),
    ToolCall(ToolCall),
    ToolResult {
        call_id: String,
        text: String,
        is_error: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub assistant_text: Option<String>,
}

pub(crate) struct ContextManager {
    items: Arc<Vec<HistoryItem>>,
}

impl Default for ContextManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextManager {
    pub(crate) fn new() -> Self {
        Self {
            items: Arc::new(Vec::new()),
        }
    }

    pub(crate) fn append_items(&mut self, items: impl IntoIterator<Item = HistoryItem>) {
        for item in items {
            self.append_item(item);
        }
    }

    pub(crate) fn append_item(&mut self, item: HistoryItem) {
        Arc::make_mut(&mut self.items).push(item);
    }

    pub(crate) fn snapshot(&self) -> Arc<Vec<HistoryItem>> {
        Arc::clone(&self.items)
    }
}
