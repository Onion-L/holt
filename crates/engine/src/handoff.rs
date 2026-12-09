//! Agent-switch handoff (tech-design §3.6, REQ-05/06).
//!
//! When the executing Agent or Antigravity instance changes, the next
//! Turn starts a fresh native session. What crosses over is Holt-owned
//! state only: the latest compaction summary, a bounded verbatim tail
//! of Holt History, the current Plan/Goal state, the working directory,
//! and the current request. The previous agent's private thinking,
//! caches, and tool state never cross — thinking blocks are stripped
//! from the tail outright, and the handoff text is an internal prompt
//! prefix: the transcript's user bubble keeps showing only what the
//! user typed.
//!
//! Same-instance model/thinking changes are *not* handoffs (the native
//! session continues); [`needs_handoff`] is exactly the segment
//! identity comparison.

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::{AssistantContent, BlockContent, ToolCall, UserContent};
use holt_proto::AgentRef;

/// Character budget for the verbatim tail (whole messages are kept or
/// dropped from the front; a single oversized message is truncated).
pub const TAIL_CHAR_BUDGET: usize = 16_000;
/// Message-count ceiling for the tail regardless of size.
pub const TAIL_MESSAGE_LIMIT: usize = 24;
const PER_MESSAGE_CAP: usize = 4_000;

#[derive(Debug, Clone, PartialEq)]
pub struct HandoffContext {
    pub compaction_summary: Option<String>,
    /// Verbatim recent History messages (the compaction-applied replay
    /// shape: summary message excluded, it rides above separately).
    pub verbatim_tail: Vec<AgentMessage>,
    /// Pre-rendered Holt Plan state (caller renders from chat state).
    pub plan_state: Option<String>,
    /// Pre-rendered Holt Goal state (or extracted objective, see
    /// [`goal_objective_from`]).
    pub goal_state: Option<String>,
    pub working_directory: String,
    pub current_request: String,
}

/// Whether moving from `previous` to `next` crosses an Agent/instance
/// boundary — the only time a handoff is generated.
pub fn needs_handoff(previous: &AgentRef, next: &AgentRef) -> bool {
    !previous.same_execution(next)
}

fn user_text(content: &UserContent) -> String {
    match content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                BlockContent::Text(text) => Some(text.text.as_str()),
                BlockContent::Image(_) => Some("[image]"),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn truncate(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    let mut out: String = text.chars().take(cap).collect();
    out.push_str("\n…[truncated]");
    out
}

/// Renders one History message for the handoff tail. Thinking blocks
/// are dropped (private agent state, REQ-06); tool calls render as a
/// compact line; everything else is plain text, capped per message.
pub fn render_message(message: &AgentMessage) -> Option<String> {
    let rendered = match message {
        AgentMessage::User(user) => format!("User: {}", user_text(&user.content)),
        AgentMessage::Assistant(assistant) => {
            let mut parts: Vec<String> = Vec::new();
            for content in &assistant.content {
                match content {
                    AssistantContent::Text(text) => parts.push(text.text.clone()),
                    // Private reasoning never crosses agents.
                    AssistantContent::Thinking(_) => {}
                    AssistantContent::ToolCall(call) => {
                        parts.push(render_tool_call(call));
                    }
                }
            }
            if parts.is_empty() {
                return None;
            }
            format!("Assistant: {}", parts.join("\n"))
        }
        AgentMessage::ToolResult(result) => {
            let text: Vec<String> = result
                .content
                .iter()
                .filter_map(|block| match block {
                    BlockContent::Text(text) => Some(text.text.clone()),
                    BlockContent::Image(_) => Some("[image]".to_string()),
                })
                .collect();
            format!("Tool result ({}): {}", result.tool_name, text.join("\n"))
        }
        AgentMessage::Custom(custom) => {
            if custom.role == "compactionSummary" {
                return None; // handled as the summary above the tail
            }
            return None;
        }
    };
    let rendered = truncate(&rendered, PER_MESSAGE_CAP);
    (!rendered.trim().is_empty()).then_some(rendered)
}

fn render_tool_call(call: &ToolCall) -> String {
    let args = serde_json::to_string(&call.arguments).unwrap_or_default();
    format!("[tool call: {} {}]", call.name, truncate(&args, 400))
}

/// Extracts the active goal objective from History: the last user
/// message carrying the Holt goal block header. The objective is the
/// text before the header line.
pub fn goal_objective_from(messages: &[AgentMessage]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        let AgentMessage::User(user) = message else {
            return None;
        };
        let text = user_text(&user.content);
        let (objective, _) = text.split_once(holt_proto::GOAL_BLOCK_HEADER)?;
        let objective = objective.trim().to_string();
        (!objective.is_empty()).then_some(objective)
    })
}

/// Builds the handoff context from Holt's compaction-applied History
/// replay. `plan_state`/`goal_state` arrive pre-rendered by the caller
/// (chat row state); when `goal_state` is `None` the objective is
/// extracted from History as a fallback.
pub fn generate_handoff(
    messages: &[AgentMessage],
    plan_state: Option<String>,
    goal_state: Option<String>,
    cwd: impl Into<String>,
    current_request: &str,
) -> HandoffContext {
    // Split at the last compaction summary: everything through it is
    // represented by the summary text; the tail is what followed.
    let (compaction_summary, tail_start) = match messages
        .iter()
        .rposition(|m| matches!(m, AgentMessage::Custom(c) if c.role == "compactionSummary"))
    {
        Some(index) => {
            let summary = match &messages[index] {
                AgentMessage::Custom(custom) => custom
                    .value
                    .get("summary")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                _ => None,
            };
            (summary, index + 1)
        }
        None => (None, 0),
    };

    let mut tail: Vec<AgentMessage> = messages[tail_start..].to_vec();
    // The opening request is appended to the handoff separately; drop
    // it from the tail when History already carries it as the last
    // user message (admission records the user entry first).
    if let Some(AgentMessage::User(user)) = tail.last()
        && user_text(&user.content).trim() == current_request.trim()
    {
        tail.pop();
    }

    // Bound the tail from the front: newest messages survive.
    let mut kept: Vec<AgentMessage> = Vec::new();
    let mut chars = 0usize;
    for message in tail.iter().rev() {
        if kept.len() >= TAIL_MESSAGE_LIMIT {
            break;
        }
        let size = render_message(message)
            .map(|r| r.chars().count())
            .unwrap_or(0);
        if !kept.is_empty() && chars + size > TAIL_CHAR_BUDGET {
            break;
        }
        chars += size;
        kept.push(message.clone());
    }
    kept.reverse();

    HandoffContext {
        compaction_summary,
        verbatim_tail: kept,
        plan_state,
        goal_state: goal_state.or_else(|| goal_objective_from(messages)),
        working_directory: cwd.into(),
        current_request: current_request.to_string(),
    }
}

/// The internal prompt prefix for the new segment's first Turn. This
/// text is agent-facing only — the transcript user bubble is built
/// from the user's own message, never from this.
pub fn format_handoff_prompt(context: &HandoffContext) -> String {
    let mut out = String::new();
    out.push_str(
        "[Internal context handed off from the previous agent in this Holt conversation. \
         Holt keeps the full visible transcript; below is the working context you continue from.]\n",
    );
    out.push_str("\nEarlier conversation summary:\n");
    match &context.compaction_summary {
        Some(summary) => out.push_str(summary.trim()),
        None => out.push_str("(no compaction summary)"),
    }
    out.push('\n');
    out.push_str("\nRecent messages:\n");
    let rendered: Vec<String> = context
        .verbatim_tail
        .iter()
        .filter_map(render_message)
        .collect();
    if rendered.is_empty() {
        out.push_str("(none)");
    } else {
        out.push_str(&rendered.join("\n\n"));
    }
    out.push('\n');
    out.push_str("\nCurrent Holt Plan state:\n");
    match &context.plan_state {
        Some(plan) => out.push_str(plan.trim()),
        None => out.push_str("(no active Holt Plan)"),
    }
    out.push('\n');
    out.push_str("\nCurrent Holt Goal:\n");
    match &context.goal_state {
        Some(goal) => out.push_str(goal.trim()),
        None => out.push_str("(no active Holt Goal)"),
    }
    out.push_str(&format!(
        "\n\nWorking directory: {}\n",
        context.working_directory
    ));
    out.push_str("\nUser's current request:\n");
    out.push_str(context.current_request.trim());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_core::agent::types::CustomAgentMessage;
    use holt_core::ai::types::{AssistantMessage, TextContent, ToolResultMessage, UserMessage};

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(UserMessage {
            role: Default::default(),
            content: UserContent::Text(text.into()),
            timestamp: 0,
        })
    }

    fn assistant_text(text: &str) -> AgentMessage {
        AgentMessage::Assistant(Box::new(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.into(),
                ..Default::default()
            })],
            ..Default::default()
        }))
    }

    fn assistant_thinking_then_text() -> AgentMessage {
        let mut message = match assistant_text("final answer") {
            AgentMessage::Assistant(inner) => *inner,
            _ => unreachable!(),
        };
        message.content.insert(
            0,
            AssistantContent::Thinking(holt_core::ai::types::ThinkingContent {
                content_type: Default::default(),
                thinking: "private reasoning".into(),
                thinking_signature: None,
                redacted: Some(false),
            }),
        );
        AgentMessage::Assistant(Box::new(message))
    }

    fn tool_result(name: &str, text: &str) -> AgentMessage {
        AgentMessage::ToolResult(Box::new(ToolResultMessage {
            tool_call_id: "call-1".into(),
            tool_name: name.into(),
            content: vec![BlockContent::Text(TextContent {
                text: text.into(),
                ..Default::default()
            })],
            ..Default::default()
        }))
    }

    fn summary(text: &str) -> AgentMessage {
        AgentMessage::Custom(CustomAgentMessage::new(
            "compactionSummary",
            serde_json::json!({ "summary": text, "tokensBefore": 100, "timestamp": 1 }),
        ))
    }

    #[test]
    fn handoff_boundary_is_agent_and_instance_only() {
        let holt = AgentRef::Holt;
        let work = AgentRef::Antigravity {
            instance_id: "work".into(),
        };
        let work_again = AgentRef::Antigravity {
            instance_id: "work".into(),
        };
        let personal = AgentRef::Antigravity {
            instance_id: "personal".into(),
        };
        assert!(needs_handoff(&holt, &work));
        assert!(needs_handoff(&work, &holt));
        assert!(needs_handoff(&work, &personal));
        assert!(!needs_handoff(&work, &work_again));
    }

    #[test]
    fn tail_strips_thinking_uses_summary_and_dedupes_current_request() {
        let messages = vec![
            user("old question"),
            summary("We decided to use pull requests."),
            user("second question"),
            assistant_thinking_then_text(),
            tool_result("bash", "exit 0"),
            user("do the thing"),
        ];
        let goal = format!("Ship the feature\n\n{}", holt_proto::GOAL_BLOCK_HEADER);
        let messages_with_goal = {
            let mut v = messages.clone();
            v.insert(3, user(&goal));
            v
        };
        let context = generate_handoff(
            &messages_with_goal,
            Some("Plan approved: steps 1-2".into()),
            None,
            "/repo",
            "do the thing",
        );
        assert_eq!(
            context.compaction_summary.as_deref(),
            Some("We decided to use pull requests.")
        );
        // Tail starts after the summary; the current request is not
        // duplicated into it.
        assert_eq!(context.verbatim_tail.len(), 4);
        assert_eq!(context.goal_state.as_deref(), Some("Ship the feature"));

        let prompt = format_handoff_prompt(&context);
        assert!(
            prompt.contains("We decided to use pull requests."),
            "{prompt}"
        );
        assert!(prompt.contains("Assistant: final answer"), "{prompt}");
        assert!(
            !prompt.contains("private reasoning"),
            "thinking never crosses: {prompt}"
        );
        assert!(prompt.contains("Tool result (bash): exit 0"), "{prompt}");
        assert!(
            prompt.contains("old question") == false,
            "summarized prefix stays out: {prompt}"
        );
        assert!(
            prompt.contains("Current Holt Plan state:\nPlan approved"),
            "{prompt}"
        );
        assert!(
            prompt.contains("User's current request:\ndo the thing"),
            "{prompt}"
        );
        assert!(prompt.contains("Working directory: /repo"), "{prompt}");
    }

    #[test]
    fn bare_conversation_formats_with_explicit_absences() {
        let context = generate_handoff(&[], None, None, "/repo", "hello");
        let prompt = format_handoff_prompt(&context);
        assert!(prompt.contains("(no compaction summary)"));
        assert!(prompt.contains("(no active Holt Plan)"));
        assert!(prompt.contains("(no active Holt Goal)"));
        assert!(prompt.contains("User's current request:\nhello"));
    }
}
