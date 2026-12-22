//! Constructors and hosts shared by more than one test group in this
//! module. Single-group fixtures stay beside their tests.

use serde_json::{Value, json};

use super::*;

pub(crate) fn frame(gross: u64, window: Option<u64>, estimated: bool) -> Value {
    json!({"gross":gross,"byKind":{"turn":{"input":40000,"output":2000,"cacheRead":3000,"cacheWrite":500}},
        "recordCount":3,"occupancy":{"tokens":40000,"contextWindow":window,"estimated":estimated}})
}

pub(crate) fn decode(value: Value) -> ChatUsage {
    WatchCoordinator::decode(value).unwrap()
}

/// The window root as the shell mounts it for selection: GPUI Kit's
/// selection layer first, then the report.
pub(crate) struct ReportHost {
    pub(crate) panel: Entity<ContextUsagePanel>,
}

impl Render for ReportHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(gpui::base::TextSelectionLayer)
            .child(self.panel.clone())
    }
}

pub(crate) fn ctx_entry(
    id: &str,
    kind: holt_proto::ChatContextEntryKind,
    name: Option<&str>,
    tokens: u64,
    content: &str,
    children: Vec<holt_proto::ChatContextEntry>,
) -> holt_proto::ChatContextEntry {
    holt_proto::ChatContextEntry {
        id: id.into(),
        kind,
        name: name.map(str::to_string),
        content: content.into(),
        estimated_tokens: tokens,
        children,
        tool_loading_state: None,
    }
}

pub(crate) fn rich_snapshot() -> holt_proto::ChatContextSnapshot {
    use holt_proto::ChatContextEntryKind as Kind;
    use holt_proto::ToolLoadingState as Loading;
    let mut loaded_tool = ctx_entry(
        "mcp-0-tool-0",
        Kind::Tool,
        Some("mcp__figma__get"),
        400,
        "schema",
        Vec::new(),
    );
    loaded_tool.tool_loading_state = Some(Loading::Loaded);
    let mut deferred_tool = ctx_entry(
        "mcp-1-tool-0",
        Kind::Tool,
        Some("mcp__linear__list"),
        300,
        "catalog",
        Vec::new(),
    );
    deferred_tool.tool_loading_state = Some(Loading::Deferred);
    holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        cwd: Some("/workspace".into()),
        preview: false,
        loading_mcp_servers: Vec::new(),
        entries: vec![
            ctx_entry(
                "system",
                Kind::SystemPrompt,
                None,
                1000,
                "system prompt body",
                Vec::new(),
            ),
            ctx_entry(
                "rule-0",
                Kind::ProjectInstructions,
                Some("/workspace/AGENTS.md"),
                500,
                "project rule body",
                Vec::new(),
            ),
            ctx_entry(
                "skills",
                Kind::Skills,
                None,
                300,
                "",
                vec![ctx_entry(
                    "skill-0",
                    Kind::Skill,
                    Some("grill"),
                    300,
                    "skill body",
                    Vec::new(),
                )],
            ),
            ctx_entry(
                "tools",
                Kind::ToolDefinitions,
                None,
                800,
                "",
                vec![
                    ctx_entry(
                        "tool-0",
                        Kind::Tool,
                        Some("read"),
                        500,
                        "read schema",
                        Vec::new(),
                    ),
                    ctx_entry(
                        "tool-1",
                        Kind::Tool,
                        Some("bash"),
                        300,
                        "bash schema",
                        Vec::new(),
                    ),
                ],
            ),
            ctx_entry(
                "mcp-0",
                Kind::McpServer,
                Some("figma"),
                400,
                "",
                vec![loaded_tool],
            ),
            ctx_entry(
                "mcp-1",
                Kind::McpServer,
                Some("linear"),
                300,
                "",
                vec![deferred_tool],
            ),
            ctx_entry(
                "message-bash",
                Kind::ToolResult,
                Some("bash"),
                200,
                "bash output",
                Vec::new(),
            ),
            ctx_entry(
                "message-read",
                Kind::ToolResult,
                Some("read"),
                100,
                "read output",
                Vec::new(),
            ),
            ctx_entry(
                "message-0",
                Kind::UserMessage,
                None,
                150,
                "user prompt",
                Vec::new(),
            ),
            ctx_entry(
                "message-1",
                Kind::AssistantMessage,
                None,
                250,
                "assistant reply",
                Vec::new(),
            ),
        ],
    }
}

pub(super) fn usage_for(
    snapshot: holt_proto::ChatContextSnapshot,
    occupancy: Occupancy,
) -> ChatUsage {
    ChatUsage {
        occupancy: holt_proto::ChatOccupancy {
            tokens: occupancy.tokens,
            context_window: occupancy.window,
            estimated: occupancy.estimated,
        },
        context: Some(Arc::new(snapshot)),
        ..Default::default()
    }
}

pub(crate) fn report_entry(
    id: &str,
    kind: holt_proto::ChatContextEntryKind,
    content: &str,
) -> holt_proto::ChatContextEntry {
    holt_proto::ChatContextEntry {
        id: id.into(),
        kind,
        name: None,
        content: content.into(),
        estimated_tokens: 1,
        children: Vec::new(),
        tool_loading_state: None,
    }
}
