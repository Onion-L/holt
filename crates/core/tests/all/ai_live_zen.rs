//! Credential-gated entry for `zen.test.ts`.

use crate::common;

use common::live::{LiveOptions, get_builtin_models, live_complete, live_env, now_millis, skip};
use holt_core::ai::types::{Context, Message, RoleUser, StopReason, UserContent, UserMessage};

#[tokio::test]
async fn opencode_model_smoke_matrix() {
    if live_env("OPENCODE_API_KEY").is_none() {
        skip("OpenCode Models Smoke Test", "OPENCODE_API_KEY");
        return;
    }
    for provider in ["opencode", "opencode-go"] {
        for model in get_builtin_models(provider) {
            let response = live_complete(
                &model,
                &Context {
                    system_prompt: None,
                    messages: vec![Message::User(UserMessage {
                        role: RoleUser,
                        content: UserContent::Text("Say hello.".to_string()),
                        timestamp: now_millis(),
                    })],
                    tools: None,
                },
                &LiveOptions {
                    session_id: (provider == "opencode-go")
                        .then(|| format!("holt-live-{provider}-{}", model.id)),
                    ..Default::default()
                },
            )
            .await;
            assert!(!response.content.is_empty(), "{provider}/{}", model.id);
            assert_eq!(
                response.stop_reason,
                StopReason::Stop,
                "{provider}/{}: {:?}",
                model.id,
                response.error_message
            );
        }
    }
}

#[tokio::test]
async fn opencode_go_chat_session_smoke() {
    if live_env("OPENCODE_API_KEY").is_none() {
        skip("OpenCode Go chat session smoke", "OPENCODE_API_KEY");
        return;
    }
    let model = get_builtin_models("opencode-go")
        .into_iter()
        .find(|model| model.id == "deepseek-v4.1-flash")
        .expect("OpenCode Go DeepSeek V4.1 Flash is in the catalog");
    let response = live_complete(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                role: RoleUser,
                content: UserContent::Text("Reply with exactly OK.".to_string()),
                timestamp: now_millis(),
            })],
            tools: None,
        },
        &LiveOptions {
            session_id: Some("holt-live-opencode-go-chat-session".to_string()),
            max_tokens: Some(128),
            ..Default::default()
        },
    )
    .await;

    assert!(
        !response.content.is_empty(),
        "{}",
        response.error_message.as_deref().unwrap_or_default()
    );
    assert_eq!(
        response.stop_reason,
        StopReason::Stop,
        "{:?}",
        response.error_message
    );
}
