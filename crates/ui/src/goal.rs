//! Goal RPC arguments, transcript marker, and live queue activity.

use crate::state::AppState;
pub use holt_proto::GoalActivityPhase as LoopPhase;
use holt_proto::{Chat, GOAL_BLOCK_HEADER, GoalStatus, RunRequest};

/// The first goal Turn's prompt, before any Composer attachments.
pub fn with_goal_block(objective: &str) -> String {
    format!("{objective}\n\n{GOAL_BLOCK_HEADER}")
}

pub(crate) fn run_request_for_chat(
    chat: &Chat,
    pickers: &crate::pickers::Pickers,
    cx: &gpui::App,
) -> Option<RunRequest> {
    if chat.config.is_some() {
        return None;
    }
    let resolved = pickers.resolved(cx);
    Some(RunRequest {
        agent: holt_proto::AgentRef::Holt,
        prompt: String::new(),
        provider: Some(resolved.provider?),
        model: resolved.model?,
        reasoning: resolved.reasoning,
        model_options: resolved.model_options,
        cwd: chat.cwd.clone()?,
        permission_mode: pickers.sticky_mode(),
        auto_approve: false,
        attachments: Vec::new(),
        worktree: None,
        workflow_requested: false,
    })
}

pub(crate) fn create_params(
    chat_id: &str,
    text: &str,
    message_id: &str,
    request: Option<RunRequest>,
) -> serde_json::Value {
    serde_json::json!({
        "chatId": chat_id,
        "text": text,
        "messageId": message_id,
        "request": request,
    })
}

pub(crate) fn confirm_clear(
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> impl Future<Output = bool> + use<> {
    use crate::i18n::t;
    let answer = window.prompt(
        gpui::PromptLevel::Warning,
        &t!("sidebar_spaces.state_card.clear_confirm_title"),
        Some(&t!("sidebar_spaces.state_card.clear_confirm_detail")),
        &[
            t!("sidebar_spaces.state_card.cancel").as_ref(),
            t!("sidebar_spaces.state_card.clear_confirm_action").as_ref(),
        ],
        cx,
    );
    async move { matches!(answer.await, Ok(1)) }
}

pub(crate) struct GoalTarget {
    pub(crate) chat_id: String,
    pub(crate) generation: Option<String>,
}

impl GoalTarget {
    pub(crate) fn selected(state: &AppState) -> Option<Self> {
        let chat = state.selected_chat_row()?;
        Some(Self {
            chat_id: chat.id.clone(),
            generation: chat.goal.as_ref()?.generation.clone(),
        })
    }

    pub(crate) fn is_current(&self, state: &AppState) -> bool {
        state.selected_chat_row().is_some_and(|chat| {
            chat.id == self.chat_id
                && chat
                    .goal
                    .as_ref()
                    .is_some_and(|goal| goal.generation == self.generation)
        })
    }
}

/// The inverse of [`with_goal_block`]: peel the trailing marker off a sent
/// message, returning the bare objective. `None` when the message carries no
/// marker — or when the header merely appears mid-body (trailing text after
/// it), which is a quote, not an arming.
pub fn strip_block(text: &str) -> Option<String> {
    strip_trailing_block(text, GOAL_BLOCK_HEADER)
}

/// Peel a `\n\n<header>` marker off the end of a sent message — the shared
/// rule of the goal and workflow marker blocks (`crate::workflow`).
pub(crate) fn strip_trailing_block(text: &str, header: &str) -> Option<String> {
    let marker = format!("\n\n{header}");
    let at = text.rfind(&marker)?;
    if !text[at + marker.len()..].trim().is_empty() {
        return None;
    }
    Some(text[..at].to_string())
}

/// A goal-loop continuation's leading label (ADR-goal-mode-verified-loop-at-turn-settle): the transcript's
/// loop row and the queue's pending row both lead with it.
pub fn round_label(kind: &holt_proto::GoalRoundKind) -> String {
    use crate::i18n::t;
    match kind {
        holt_proto::GoalRoundKind::Continue(n) => t!("sidebar_spaces.goal.round", n = n).into(),
        holt_proto::GoalRoundKind::Resume => t!("sidebar_spaces.goal.resumed").into(),
        holt_proto::GoalRoundKind::Retry => t!("sidebar_spaces.goal.retry").into(),
    }
}

/// The goal row and its activity arrive on separate watches. Reject
/// a phase from another generation while the two catch up.
pub fn loop_phase(state: &AppState) -> Option<LoopPhase> {
    let goal = state.selected_chat_row()?.goal.as_ref();
    let activity = state.message_queue.as_ref()?.goal_activity.as_ref()?;
    if activity.generation.as_ref() != goal.and_then(|goal| goal.generation.as_ref()) {
        return None;
    }
    let status = goal.map(|goal| goal.status);
    let matches_status = match activity.phase {
        LoopPhase::Stopping => {
            matches!(status, None | Some(GoalStatus::Active | GoalStatus::Paused))
        }
        LoopPhase::Paused => status == Some(GoalStatus::Paused),
        LoopPhase::Blocked => status == Some(GoalStatus::Blocked),
        _ => status == Some(GoalStatus::Active),
    };
    matches_status.then_some(activity.phase)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_goal(status: &str) -> crate::state::AppState {
        let mut state = crate::state::AppState::new();
        state.chats = vec![
            serde_json::from_value(serde_json::json!({
                "id": "c", "deviceId": "d", "archived": false, "cwd": "/tmp",
                "createdAt": "2026-10-10T00:00:00Z",
                "goal": {
                    "text": "ship it", "status": status, "iteration": 1, "generation": "current",
                    "noProgress": 0, "evalFailures": 0,
                    "startedAt": "2026-10-10T00:00:00Z"
                }
            }))
            .unwrap(),
        ];
        state.selected_chat = Some("c".into());
        state.message_queue = Some(holt_proto::MessageQueue::default());
        state
    }

    fn set_activity(
        state: &mut crate::state::AppState,
        generation: Option<&str>,
        phase: LoopPhase,
    ) {
        state.message_queue.as_mut().unwrap().goal_activity = Some(holt_proto::GoalActivity {
            generation: generation.map(str::to_owned),
            phase,
        });
    }

    #[test]
    fn the_goal_phase_requires_activity_for_the_current_generation() {
        let mut state = state_with_goal("active");
        state.message_queue = None;
        assert_eq!(loop_phase(&state), None);
        state.message_queue = Some(holt_proto::MessageQueue::default());
        state.message_queue.as_mut().unwrap().active_message_id = Some("m".into());
        assert_eq!(
            loop_phase(&state),
            None,
            "a regular Turn has no Goal activity"
        );
        set_activity(&mut state, Some("previous"), LoopPhase::Checking);
        assert_eq!(loop_phase(&state), None);
        for activity in [
            LoopPhase::Queued,
            LoopPhase::Starting,
            LoopPhase::Working,
            LoopPhase::Checking,
            LoopPhase::AwaitingAnswer,
        ] {
            set_activity(&mut state, Some("current"), activity);
            assert_eq!(loop_phase(&state), Some(activity));
        }
        state.message_queue.as_mut().unwrap().active_message_id = None;
        set_activity(&mut state, Some("current"), LoopPhase::Stopping);
        assert_eq!(
            loop_phase(&state),
            Some(LoopPhase::Stopping),
            "a failed Goal is still Active until its pause commits"
        );
    }

    #[test]
    fn the_goal_phase_tracks_pause_and_clear_until_cleanup() {
        let mut state = state_with_goal("paused");
        set_activity(&mut state, Some("previous"), LoopPhase::Working);
        assert_eq!(
            loop_phase(&state),
            None,
            "wait for the new queue frame before offering Resume"
        );
        set_activity(&mut state, Some("current"), LoopPhase::Paused);
        assert_eq!(loop_phase(&state), Some(LoopPhase::Paused));
        let mut blocked = state_with_goal("blocked");
        set_activity(&mut blocked, Some("current"), LoopPhase::Blocked);
        assert_eq!(loop_phase(&blocked), Some(LoopPhase::Blocked));
        set_activity(&mut state, Some("current"), LoopPhase::Stopping);
        assert_eq!(loop_phase(&state), Some(LoopPhase::Stopping));
        state.chats[0].goal = None;
        set_activity(&mut state, None, LoopPhase::Stopping);
        assert_eq!(loop_phase(&state), Some(LoopPhase::Stopping));
        state.message_queue = None;
        assert_eq!(loop_phase(&state), None);
    }

    #[test]
    fn folds_the_marker_under_the_objective() {
        let out = with_goal_block("ship the login page");
        assert!(out.starts_with("ship the login page\n\n"));
        assert!(out.ends_with(GOAL_BLOCK_HEADER));
    }

    #[test]
    fn a_sent_goal_block_strips_back_to_the_objective() {
        assert_eq!(
            strip_block(&with_goal_block("ship it")).as_deref(),
            Some("ship it")
        );
    }

    #[test]
    fn a_prompt_quoting_the_header_mid_body_is_left_alone() {
        let text = format!("write about it:\n\n{GOAL_BLOCK_HEADER}\nand more");
        assert_eq!(strip_block(&text), None);
    }

    #[test]
    fn a_trailing_header_without_the_blank_line_does_not_match() {
        let text = format!("write about it\n{GOAL_BLOCK_HEADER}");
        assert_eq!(strip_block(&text), None);
    }
}
