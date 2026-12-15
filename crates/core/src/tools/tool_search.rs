use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{InvocationOutput, JsonSchema, ToolOutput};
use crate::model::ToolDefinition;

pub(super) const NAME: &str = "tool_search";
const MAX_QUERY_BYTES: usize = 512;
const MAX_RESULTS: usize = 3;

pub(super) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: NAME.to_owned(),
        description: "Find additional enabled tools for the current task. If you need a capability unavailable in the current tool list, search using its exact name or short English keywords, such as 'edit file'. Returned tools can be called on the next step.".to_owned(),
        parameters: JsonSchema::object([("query", JsonSchema::String)], &["query"]),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    query: String,
}

#[derive(Serialize)]
struct Match<'a> {
    name: &'a str,
    description: &'a str,
}

#[derive(Serialize)]
struct SearchResult<'a> {
    tools: Vec<Match<'a>>,
}

pub(super) fn execute(arguments: &str, candidates: &[&ToolDefinition]) -> InvocationOutput {
    let failure = |message| InvocationOutput {
        output: ToolOutput::error(message),
        discovered: Vec::new(),
    };
    let Ok(args) = serde_json::from_str::<Arguments>(arguments) else {
        return failure("tool_search expects a JSON object with a string query");
    };
    let query = args.query.trim();
    if query.is_empty() || query.len() > MAX_QUERY_BYTES {
        return failure("query must be between 1 and 512 bytes");
    }
    let normalized = query.to_lowercase();
    let query_terms: BTreeSet<_> = terms(&normalized).collect();
    let mut ranked = Vec::new();
    for &definition in candidates {
        let name = definition.name.to_lowercase();
        let description = definition.description.to_lowercase();
        let name_matches = terms(&name)
            .filter(|term| query_terms.contains(term))
            .count();
        let description_matches = terms(&description)
            .filter(|term| query_terms.contains(term))
            .collect::<BTreeSet<_>>()
            .len();
        let exact = name == normalized;
        if exact || name_matches > 0 || description_matches > 0 {
            ranked.push(((exact, name_matches, description_matches), definition));
        }
    }
    ranked.sort_unstable_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.name.cmp(&right.name))
    });
    let tools: Vec<_> = ranked
        .into_iter()
        .take(MAX_RESULTS)
        .map(|(_, definition)| Match {
            name: &definition.name,
            description: &definition.description,
        })
        .collect();
    let discovered = tools.iter().map(|tool| tool.name.to_owned()).collect();
    InvocationOutput {
        output: ToolOutput {
            text: serde_json::to_string(&SearchResult { tools }).expect("serialize search result"),
            is_error: false,
        },
        discovered,
    }
}

fn terms(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|term| !term.is_empty())
}
