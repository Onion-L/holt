//! The attachment-ref text transport: how image references ride the user
//! message's plain text (which is exactly what persists in the doc), plus the
//! parser that splits them back out for rendering.
//!
//! New sends never use this trailer — images travel as path references
//! (`path_refs.rs`), pasted ones as Managed images. The parser stays because
//! messages sent by older builds persist in Transcripts and must keep
//! rendering their thumbnails.

use std::time::Duration;

use gpui::{BackgroundExecutor, SharedString};

use holt_proto::FileSearchMatch;
use holt_rpc::{RpcError, methods};

use crate::i18n::t;
use crate::state::EngineHandle;

// ---------------------------------------------------------------------------
// Text transport (message-attachments.ts)
// ---------------------------------------------------------------------------

/// The body used for image-only sends (`use-attachments.ts`).
pub const ATTACHMENT_ONLY_TEXT: &str = "See the attached image(s).";

/// How attachments ride the prompt (use-attachments.ts `withAttachments`):
/// plain local paths appended to the text — the files are staged on the device
/// that runs the agent, so the agent can open them with its own tools; the
/// same text is what persists as the user doc entry.
pub fn with_attachments(text: &str, paths: &[String]) -> String {
    if paths.is_empty() {
        return text.to_string();
    }
    let refs: Vec<String> = paths.iter().map(|p| format!("- {p}")).collect();
    let body = if text.is_empty() {
        ATTACHMENT_ONLY_TEXT
    } else {
        text
    };
    format!(
        "{body}\n\nAttached images (local files — open them to view):\n{}",
        refs.join("\n")
    )
}

/// An attachment ref parsed back out of a user message's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserImageAttachment {
    pub id: String,
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUserMessage {
    /// The visible prompt (the refs trailer stripped; empty for image-only sends).
    pub text: String,
    pub attachments: Vec<UserImageAttachment>,
}

fn name_from_path(path: &str) -> String {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() {
        t!("pickers_dialogs.attachments.image_name_fallback").into_owned()
    } else {
        name.to_string()
    }
}

/// Find the refs trailer: a blank line, then a line starting (case-insensitive)
/// with `Attached images (local files` and ending `):`. Returns
/// `(body_end, refs_start)` byte offsets — the tolerant equivalent of holt's
/// `ATTACHED_IMAGES_RE`.
fn find_refs_marker(content: &str) -> Option<(usize, usize)> {
    let lower = content.to_ascii_lowercase();
    let needle = "\n\nattached images (local files";
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(needle) {
        let gap = from + rel;
        let line_start = gap + 2;
        let line_end = content[line_start..]
            .find('\n')
            .map(|p| line_start + p)
            .unwrap_or(content.len());
        let line = content[line_start..line_end].trim_end_matches('\r');
        if line.ends_with("):") {
            let refs_start = (line_end + 1).min(content.len());
            return Some((gap, refs_start));
        }
        from = line_start;
    }
    None
}

/// message-attachments.ts `parseUserMessageImages`: split the visible prompt
/// from its attachment-ref trailer.
pub fn parse_user_message_images(content: &str) -> ParsedUserMessage {
    let Some((body_end, refs_start)) = find_refs_marker(content) else {
        return ParsedUserMessage {
            text: content.to_string(),
            attachments: Vec::new(),
        };
    };
    let body = content[..body_end].trim_end();
    let attachments: Vec<UserImageAttachment> = content[refs_start..]
        .lines()
        .filter_map(|line| {
            let path = line.trim_start().strip_prefix("- ")?.trim();
            (!path.is_empty()).then(|| path.to_string())
        })
        .enumerate()
        .map(|(index, path)| UserImageAttachment {
            id: format!("{index}:{path}"),
            name: name_from_path(&path),
            path,
        })
        .collect();
    if attachments.is_empty() {
        return ParsedUserMessage {
            text: content.to_string(),
            attachments,
        };
    }
    ParsedUserMessage {
        text: if body.trim() == ATTACHMENT_ONLY_TEXT {
            String::new()
        } else {
            body.to_string()
        },
        attachments,
    }
}

/// message-attachments.ts `userMessageRailText`: what the rail/sidebar shows
/// for a user message ("Attached image" / "N attached images" when image-only).
pub fn user_message_rail_text(content: &str) -> String {
    let parsed = parse_user_message_images(content);
    if !parsed.text.trim().is_empty() {
        return parsed.text;
    }
    match parsed.attachments.len() {
        0 => content.to_string(),
        // Manual plural selection (no CLDR): the call site picks .one/.other.
        1 => t!("pickers_dialogs.attachments.attached_images.one").into_owned(),
        n => t!(
            "pickers_dialogs.attachments.attached_images.other",
            count = n
        )
        .into_owned(),
    }
}

// ---------------------------------------------------------------------------
// Shared RPC deadline helper
// ---------------------------------------------------------------------------

/// Race an RPC against `timeout` on the gpui background executor (these
/// futures run under `cx.spawn`, so tokio's timer reactor isn't available).
/// Like [`call_with_timeout`], but keeps the typed [`holt_rpc::RpcError`]
/// so a caller can branch on `UnknownMethod` for an old-backend fallback
/// while a timeout remains a transport-level failure that never switches
/// route.
pub(crate) async fn call_rpc_with_timeout(
    engine: &EngineHandle,
    executor: &BackgroundExecutor,
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, holt_rpc::RpcError> {
    let call = engine.client().call(method, params);
    let timer = executor.timer(timeout);
    futures::pin_mut!(call);
    match futures::future::select(call, timer).await {
        futures::future::Either::Left((result, _)) => result,
        futures::future::Either::Right(_) => {
            Err(holt_rpc::RpcError::Transport(format!("{method} timed out")))
        }
    }
}

pub(crate) async fn call_with_timeout(
    engine: &EngineHandle,
    executor: &BackgroundExecutor,
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let call = engine.client().call(method, params);
    let timer = executor.timer(timeout);
    futures::pin_mut!(call);
    match futures::future::select(call, timer).await {
        futures::future::Either::Left((result, _)) => result.map_err(|e| e.to_string()),
        futures::future::Either::Right(_) => Err(format!("{method} timed out")),
    }
}

// ---------------------------------------------------------------------------
// Shared SearchFiles plumbing (the `@` mention popup and the ⌘P find-file
// palette ride the same RPC with the same cadence)
// ---------------------------------------------------------------------------

/// A failed `SearchFiles` call, translated for its popup. `UnknownMethod` is
/// the version-skew case: `SearchFiles` shipped after v0.1.9, so an engine
/// older than that answers "unknown method".
pub(crate) fn search_files_error(err: &RpcError) -> SharedString {
    match err {
        RpcError::UnknownMethod(_) => {
            t!("pickers_dialogs.attachments.file_search_unavailable").into()
        }
        RpcError::Transport(_) | RpcError::Closed => {
            t!("pickers_dialogs.attachments.engine_unreachable").into()
        }
        RpcError::BadParams(_) | RpcError::Failed(_) | RpcError::Coded { .. } => {
            t!("pickers_dialogs.attachments.file_search_failed").into()
        }
    }
}

/// One keystroke-scoped `SearchFiles` round trip: a short debounce (one full
/// workspace walk per keystroke is too many), the call, a single 250ms retry
/// that rides out a cold engine start, and the decode. Errors arrive
/// pre-translated through [`search_files_error`]. Exactly one of
/// `chat_id`/`space_id` is Some, mirroring the RPC's selector.
pub(crate) async fn search_files(
    engine: &EngineHandle,
    executor: &BackgroundExecutor,
    query: &str,
    chat_id: Option<&str>,
    space_id: Option<&str>,
) -> Result<Vec<FileSearchMatch>, SharedString> {
    executor.timer(Duration::from_millis(80)).await;
    let mut params = serde_json::Map::new();
    params.insert("query".into(), serde_json::json!(query));
    if let Some(chat_id) = chat_id {
        params.insert("chatId".into(), serde_json::json!(chat_id));
    } else if let Some(space_id) = space_id {
        params.insert("spaceId".into(), serde_json::json!(space_id));
    }
    let params = serde_json::Value::Object(params);
    let mut result = engine
        .client()
        .call(methods::SEARCH_FILES, params.clone())
        .await;
    if matches!(result, Err(RpcError::Transport(_)) | Err(RpcError::Closed)) {
        executor.timer(Duration::from_millis(250)).await;
        result = engine.client().call(methods::SEARCH_FILES, params).await;
    }
    match result {
        Ok(value) => serde_json::from_value::<Vec<FileSearchMatch>>(value).map_err(|err| {
            tracing::warn!(%err, "file search decode failed");
            t!("pickers_dialogs.attachments.file_search_failed").into()
        }),
        Err(err) => Err(search_files_error(&err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_attachments_round_trips_through_parse() {
        let paths = vec!["/data/uploads/ab-cat.png".to_string(), "/x/dog.jpg".into()];
        let content = with_attachments("look at these", &paths);
        let parsed = parse_user_message_images(&content);
        assert_eq!(parsed.text, "look at these");
        assert_eq!(parsed.attachments.len(), 2);
        assert_eq!(parsed.attachments[0].path, "/data/uploads/ab-cat.png");
        assert_eq!(parsed.attachments[0].name, "ab-cat.png");
        assert_eq!(parsed.attachments[1].name, "dog.jpg");
        assert_eq!(parsed.attachments[0].id, "0:/data/uploads/ab-cat.png");
    }

    #[test]
    fn image_only_send_hides_placeholder_body() {
        let content = with_attachments("", &["/a/b.png".to_string()]);
        assert!(content.starts_with(ATTACHMENT_ONLY_TEXT));
        let parsed = parse_user_message_images(&content);
        assert_eq!(parsed.text, "");
        assert_eq!(parsed.attachments.len(), 1);
    }

    #[test]
    fn plain_text_passes_through_unchanged() {
        assert_eq!(with_attachments("hello", &[]), "hello");
        let parsed = parse_user_message_images("hello\n\nno images here");
        assert!(parsed.attachments.is_empty());
        assert_eq!(parsed.text, "hello\n\nno images here");
    }

    #[test]
    fn marker_is_case_insensitive_and_requires_ref_lines() {
        let parsed = parse_user_message_images(
            "hi\n\nATTACHED IMAGES (local files — open them to view):\n- /p/q.png",
        );
        assert_eq!(parsed.attachments.len(), 1);
        // A trailer with no valid `- path` lines is left as plain text.
        let empty = parse_user_message_images(
            "hi\n\nAttached images (local files — open them to view):\nnothing",
        );
        assert!(empty.attachments.is_empty());
        assert!(empty.text.contains("Attached images"));
    }

    #[test]
    fn rail_text_summarizes_image_only_sends() {
        let _locale = crate::i18n::tests::locale_lock();
        let one = with_attachments("", &["/a/b.png".to_string()]);
        assert_eq!(user_message_rail_text(&one), "Attached image");
        let two = with_attachments("", &["/a/b.png".to_string(), "/c/d.png".into()]);
        assert_eq!(user_message_rail_text(&two), "2 attached images");
        let with_text = with_attachments("fix this", &["/a/b.png".to_string()]);
        assert_eq!(user_message_rail_text(&with_text), "fix this");
        assert_eq!(user_message_rail_text("plain"), "plain");
    }
}
