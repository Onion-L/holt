//! Disposable-session text completion (tech-design §3.9): the small
//! `complete_text` seam behind auxiliary calls — the Goal verifier here,
//! automatic titles next. A throwaway native session in the instance
//! profile's scratch space: no tools (the handler denies everything),
//! no chat binding, no transcript writes. The caller's system framing
//! rides the declared Antigravity append channel as an appendix — the
//! native base prompt is never overridden, and the stricter caller-side
//! parsers (the goal verdict protocol) still gate the reply.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use holt_acp::schema::ContentBlock;
use holt_proto::ReasoningLevel;
use tokio_util::sync::CancellationToken;

use super::execute::{CallTracker, ExternalSink, NormalizedEvent, execute_prompt};
use super::profile;
use super::runtime::RuntimeLease;

struct TextSink {
    text: String,
}

impl ExternalSink for TextSink {
    fn event<'a>(&'a mut self, event: NormalizedEvent) -> holt_acp::BoxFuture<'a, ()> {
        Box::pin(async move {
            if let NormalizedEvent::Text(text) = event {
                self.text.push_str(&text);
            }
        })
    }
}

/// Runs one tool-less completion on `target_model` (plus `reasoning`
/// when the runtime offers the level). `env` is the instance's scrubbed
/// child env; `profile_dir` doubles as the scratch cwd so a disposable
/// session never creates files in a project directory.
#[allow(clippy::too_many_arguments)]
pub async fn complete_text(
    lease: &RuntimeLease,
    env: &BTreeMap<String, String>,
    profile_dir: &Path,
    target_model: Option<&str>,
    reasoning: Option<ReasoningLevel>,
    system_appendix: Option<&str>,
    user_text: &str,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let options = holt_acp::ConnectOptions::new(lease.path.clone(), profile_dir.to_path_buf())
        .args(profile::acp_args(profile_dir))
        .env(super::runtime::RuntimeLease::child_env(env.clone()))
        .startup_timeout(std::time::Duration::from_secs(20));
    let mut connection =
        holt_acp::AcpConnection::connect(options, Arc::new(holt_acp::permissions::DenyAllHandler))
            .await
            .map_err(|e| e.to_string())?;
    connection
        .initialize(&holt_acp::InitializeOptions::default())
        .await
        .map_err(|e| e.to_string())?;

    let mut config = holt_acp::SessionConfig {
        cwd: profile_dir.to_path_buf(),
        ..Default::default()
    };
    if let Some(appendix) = system_appendix {
        let mut prompt_meta = serde_json::Map::new();
        prompt_meta.insert(
            "append".into(),
            serde_json::Value::String(appendix.to_string()),
        );
        let mut antigravity = serde_json::Map::new();
        antigravity.insert(
            "systemPrompt".into(),
            serde_json::Value::Object(prompt_meta),
        );
        let mut meta = serde_json::Map::new();
        meta.insert("antigravity".into(), serde_json::Value::Object(antigravity));
        config.meta = Some(meta);
    }
    let session = connection
        .session_new(config)
        .await
        .map_err(|e| e.to_string())?;

    // Steer the disposable session onto the requested model/thinking
    // when the runtime offers selectors for them.
    if target_model.is_some() || reasoning.is_some() {
        let options = session.config_options.unwrap_or_default();
        let discovered = super::catalog::parse_config_options(&options);
        if let (Some(model), Some(config_id)) = (target_model, &discovered.model_config_id)
            && discovered.current_model.as_deref() != Some(model)
        {
            let _ = connection
                .set_config_option(
                    &session.session_id,
                    config_id,
                    holt_acp::session::config_value_id(model.to_string()),
                )
                .await;
        }
        if let (Some(level), Some(choice), Some(config_id)) = (
            reasoning,
            reasoning.and_then(|level| super::catalog::choice_for_level(&options, level)),
            discovered.thinking_config_id.as_ref(),
        ) {
            let _ = level;
            let _ = connection
                .set_config_option(
                    &session.session_id,
                    config_id,
                    holt_acp::session::config_value_id(choice),
                )
                .await;
        }
    }

    let connection = Arc::new(connection);
    let mut sink = TextSink {
        text: String::new(),
    };
    let tracker = CallTracker::new();
    let outcome = execute_prompt(
        connection.clone(),
        &session.session_id,
        "disposable-completion",
        vec![ContentBlock::Text(holt_acp::schema::TextContent::new(
            user_text.to_string(),
        ))],
        &mut sink,
        &tracker,
        cancel,
    )
    .await;
    let _ = connection.session_close(&session.session_id).await;
    connection.shutdown().await;

    if outcome.cancelled {
        return Err("cancelled".into());
    }
    if outcome.stop_reason.starts_with("error") {
        return Err(outcome.stop_reason);
    }
    Ok(sink.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const FAKE: &str = r##"
import json, sys
LOG = "__LOG__"
state = {"model": "m1"}
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def log(line):
    with open(LOG, "a") as f: f.write(line + "\n")
def options():
    return [{"id":"model","name":"Model","category":"model","type":"select","currentValue":state["model"],"options":[{"value":"m1","name":"M1"},{"value":"m2","name":"M2"}]}]
while True:
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    msg = json.loads(line); m = msg.get("method"); mid = msg.get("id"); params = msg.get("params") or {}
    log(m + " meta=" + json.dumps(params.get("_meta") or {})[:120])
    if m == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"sess-1","configOptions":options()}})
    elif m == "session/set_config_option":
        state["model"] = params.get("value")
        send({"jsonrpc":"2.0","id":mid,"result":{"configOptions":options()}})
    elif m == "session/prompt":
        text = params["prompt"][0]["text"]
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"COMPLETE: checked " + state["model"] + " for: " + text[:12]}}}})
        send({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"result":{}})
"##;

    fn write_fake(dir: &Path) -> (PathBuf, PathBuf) {
        let log = dir.join("methods.log");
        let script = dir.join("agy");
        let body = FAKE.replace("__LOG__", log.to_str().unwrap());
        std::fs::write(&script, format!("#!/usr/bin/env python3\n{body}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (script, log)
    }

    #[tokio::test]
    async fn disposable_completion_switches_model_and_collects_text() {
        let dir = tempfile::tempdir().unwrap();
        let (script, log) = write_fake(dir.path());
        let lease = RuntimeLease::for_test(script);
        let env = std::env::vars().collect::<BTreeMap<String, String>>();
        let reply = complete_text(
            &lease,
            &env,
            dir.path(),
            Some("m2"),
            None,
            Some("You are the goal verifier."),
            "is it done?",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(reply, "COMPLETE: checked m2 for: is it done?");
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(logged.contains("session/set_config_option"), "{logged}");
        assert!(
            logged.contains("You are the goal verifier."),
            "system framing rode the append meta: {logged}"
        );
    }
}
