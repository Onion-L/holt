//! Port of `pi-core/ai/src/utils/deferred-tools.ts`.

use std::collections::BTreeSet;

use indexmap::IndexMap;

use crate::ai::types::{AssistantContent, Context, Message, Tool};

/// Whether the model's provider leaves tools marked for deferred loading out
/// of its static tool list, sending only a reference or a later tool-search
/// result instead. Each arm mirrors the switch its provider's `build_params`
/// passes to [`split_deferred_tools`]; a provider that does not defer sends
/// every schema in full.
pub fn model_defers_tool_schemas(model: &crate::ai::types::Model) -> bool {
    use crate::ai::api;
    use crate::ai::types::{DeferredToolsMode, known_api};
    match model.api.as_str() {
        known_api::ANTHROPIC_MESSAGES => api::anthropic_messages::supports_tool_references(model),
        known_api::OPENAI_RESPONSES => {
            let compat = api::openai_responses::get_compat(model);
            compat.supports_additional_tools || compat.supports_tool_search
        }
        known_api::OPENAI_CODEX_RESPONSES => model.compat.as_ref().is_some_and(|compat| {
            compat.supports_additional_tools == Some(true)
                || compat.supports_tool_search == Some(true)
        }),
        known_api::OPENAI_COMPLETIONS => {
            api::openai_completions::get_compat(model).deferred_tools_mode
                == Some(DeferredToolsMode::Kimi)
        }
        _ => false,
    }
}

/// Port of `splitDeferredTools`: splits current tools into static and
/// deferred definitions. Added names deliver and defer; deferred-only names
/// only remove definitions from the static list.
pub fn split_deferred_tools(
    context: &Context,
    enabled: bool,
    normalize_name: impl Fn(&str) -> String,
) -> DeferredToolSplit {
    // TypeScript deduplicates into a `Map`, which keeps insertion order; the
    // immediate tool list and the deferred map both preserve the context's
    // declaration order.
    let mut unique_tools: IndexMap<String, Tool> = IndexMap::new();
    for tool in context.tools.iter().flatten() {
        unique_tools.insert(normalize_name(&tool.name), tool.clone());
    }
    if !enabled {
        return DeferredToolSplit {
            immediate: unique_tools.into_values().collect(),
            deferred: IndexMap::new(),
        };
    }

    let mut deferred_names = BTreeSet::new();
    let mut used_names = BTreeSet::new();
    for message in &context.messages {
        match message {
            Message::Assistant(assistant) => {
                for block in &assistant.content {
                    if let AssistantContent::ToolCall(tool_call) = block {
                        used_names.insert(normalize_name(&tool_call.name));
                    }
                }
            }
            Message::ToolResult(result) => {
                for name in result
                    .added_tool_names
                    .iter()
                    .flatten()
                    .chain(result.deferred_tool_names.iter().flatten())
                {
                    let normalized_name = normalize_name(name);
                    if !used_names.contains(&normalized_name) {
                        deferred_names.insert(normalized_name);
                    }
                }
            }
            Message::User(_) => {}
        }
    }

    let mut immediate = Vec::new();
    let mut deferred = IndexMap::new();
    for (name, tool) in unique_tools {
        if deferred_names.contains(&name) {
            deferred.insert(name, tool);
        } else {
            immediate.push(tool);
        }
    }
    DeferredToolSplit {
        immediate,
        deferred,
    }
}

/// Port of the `{ immediate, deferred }` result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeferredToolSplit {
    pub immediate: Vec<Tool>,
    /// Deferred tools keyed by normalized tool name, in declaration order
    /// (the TypeScript `Map` iteration order).
    pub deferred: IndexMap<String, Tool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::types::{
        AssistantContent, AssistantMessage, RoleAssistant, RoleToolResult, RoleUser, TextContent,
        ToolResultMessage, UserContent, UserMessage,
    };
    use crate::ai::types::{DeferredToolsMode, known_api};

    fn tool(name: &str) -> Tool {
        Tool {
            name: name.to_string(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            constrained_sampling: None,
        }
    }

    fn marker_context(added: &[&str]) -> Context {
        Context {
            messages: vec![
                Message::Assistant(Box::new(AssistantMessage {
                    role: RoleAssistant,
                    content: vec![AssistantContent::Text(TextContent {
                        text: "working".to_string(),
                        ..Default::default()
                    })],
                    ..Default::default()
                })),
                Message::ToolResult(Box::new(ToolResultMessage {
                    role: RoleToolResult,
                    tool_call_id: "call_1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![],
                    added_tool_names: Some(added.iter().map(|s| s.to_string()).collect()),
                    ..Default::default()
                })),
                Message::User(UserMessage {
                    role: RoleUser,
                    content: UserContent::Text("next".to_string()),
                    timestamp: 0,
                }),
            ],
            tools: Some(vec![tool("read"), tool("search"), tool("write")]),
            ..Default::default()
        }
    }

    /// The TypeScript split preserves `Map` insertion order for both the
    /// immediate list and the deferred map (`[...uniqueTools]` iteration).
    #[test]
    fn preserves_declaration_order_for_immediate_and_deferred() {
        let split =
            split_deferred_tools(&marker_context(&["search"]), true, |name| name.to_string());
        assert_eq!(
            split
                .immediate
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["read", "write"]
        );
        assert_eq!(
            split
                .deferred
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["search"]
        );
    }

    /// Unknown marker names defer nothing and keep every tool immediate.
    #[test]
    fn ignores_markers_without_matching_tools() {
        let split = split_deferred_tools(&marker_context(&["nope"]), true, |name| name.to_string());
        assert_eq!(split.deferred.len(), 0);
        assert_eq!(split.immediate.len(), 3);
    }

    fn model(api: &str) -> crate::ai::types::Model {
        crate::ai::types::Model {
            id: "test-model".to_string(),
            api: api.to_string(),
            ..Default::default()
        }
    }

    fn anthropic(id: &str) -> crate::ai::types::Model {
        crate::ai::compat::get_model("anthropic", id)
            .unwrap_or_else(|| panic!("missing model {id}"))
    }

    /// Anthropic defers through tool references: first-party Opus and Sonnet
    /// models yes, Haiku no, and an explicit compat flag overrides either.
    #[test]
    fn anthropic_follows_tool_reference_support() {
        assert!(model_defers_tool_schemas(&anthropic("claude-opus-4-6")));
        assert!(!model_defers_tool_schemas(&anthropic("claude-haiku-4-5")));
        let mut off = anthropic("claude-opus-4-6");
        off.compat = Some(crate::ai::types::ModelCompat {
            supports_tool_references: Some(false),
            ..Default::default()
        });
        assert!(!model_defers_tool_schemas(&off));
    }

    /// Responses defers when either flag is on — additional tools or client
    /// tool search — and sends everything statically with neither.
    #[test]
    fn responses_follows_either_flag() {
        let mut model = model(known_api::OPENAI_RESPONSES);
        assert!(!model_defers_tool_schemas(&model));
        model.compat = Some(crate::ai::types::ModelCompat {
            supports_additional_tools: Some(true),
            ..Default::default()
        });
        assert!(model_defers_tool_schemas(&model));
        model.compat = Some(crate::ai::types::ModelCompat {
            supports_additional_tools: Some(false),
            supports_tool_search: Some(true),
            ..Default::default()
        });
        assert!(model_defers_tool_schemas(&model));
        model.compat = Some(crate::ai::types::ModelCompat {
            supports_additional_tools: Some(false),
            supports_tool_search: Some(false),
            ..Default::default()
        });
        assert!(!model_defers_tool_schemas(&model));
    }

    /// Codex reads the same two flags straight off the model's compat, and
    /// its absent compat defers nothing.
    #[test]
    fn codex_follows_the_same_two_flags() {
        let mut model = model(known_api::OPENAI_CODEX_RESPONSES);
        assert!(!model_defers_tool_schemas(&model));
        model.compat = Some(crate::ai::types::ModelCompat {
            supports_tool_search: Some(true),
            ..Default::default()
        });
        assert!(model_defers_tool_schemas(&model));
        model.compat = Some(crate::ai::types::ModelCompat {
            supports_additional_tools: Some(true),
            ..Default::default()
        });
        assert!(model_defers_tool_schemas(&model));
        model.compat = Some(crate::ai::types::ModelCompat {
            supports_additional_tools: Some(false),
            supports_tool_search: Some(false),
            ..Default::default()
        });
        assert!(!model_defers_tool_schemas(&model));
    }

    /// Completions defers only in explicit Kimi mode; auto-detection never
    /// turns it on.
    #[test]
    fn completions_defers_only_in_kimi_mode() {
        let mut model = model(known_api::OPENAI_COMPLETIONS);
        assert!(!model_defers_tool_schemas(&model));
        model.compat = Some(crate::ai::types::ModelCompat {
            deferred_tools_mode: Some(DeferredToolsMode::Kimi),
            ..Default::default()
        });
        assert!(model_defers_tool_schemas(&model));
    }

    /// Providers that never call `split_deferred_tools` send every schema.
    #[test]
    fn other_apis_never_defer() {
        assert!(!model_defers_tool_schemas(&model(
            known_api::GOOGLE_GENERATIVE_AI
        )));
        assert!(!model_defers_tool_schemas(&model(
            known_api::AZURE_OPENAI_RESPONSES
        )));
    }
}
