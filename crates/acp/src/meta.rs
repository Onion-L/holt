//! `_meta` capability negotiation (tech-design §2.4/§3.3): version-gated
//! Antigravity extensions are discovered from what the runtime actually
//! declares, never assumed from its version string.

use crate::schema::{InitializeResponse, Meta};

/// Walks a nested `_meta` object by key path (`["antigravity",
/// "systemPrompt", "append"]`).
pub fn meta_get<'a>(meta: Option<&'a Meta>, path: &[&str]) -> Option<&'a serde_json::Value> {
    let mut current = meta?.get(path.first().copied()?)?;
    for key in &path[1..] {
        current = current.get(key)?;
    }
    Some(current)
}

/// Whether `_meta` at `path` is the literal `true`.
pub fn meta_flag(meta: Option<&Meta>, path: &[&str]) -> bool {
    meta_get(meta, path).and_then(serde_json::Value::as_bool) == Some(true)
}

/// The runtime declared the Antigravity system-prompt append channel
/// (`_meta.antigravity.systemPrompt.append == true`). Without the
/// standard ACP append capability *or* this flag, a version cannot carry
/// Holt's cross-agent instructions and is not admissible (tech-design
/// §3.7).
pub fn antigravity_append_supported(response: &InitializeResponse) -> bool {
    meta_flag(
        response.meta.as_ref(),
        &["antigravity", "systemPrompt", "append"],
    )
}

/// The runtime declared HTTP MCP support in `_meta`. Standard capability
/// negotiation (`agent_capabilities.mcp_capabilities.http`) is checked by
/// the caller first; this is the Antigravity-specific declaration.
pub fn meta_http_mcp(meta: Option<&Meta>) -> bool {
    meta_flag(meta, &["antigravity", "mcp", "http"]) || meta_flag(meta, &["mcp", "http"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn meta_paths_walk_nested_objects() {
        let meta: Meta = serde_json::from_value(json!({
            "antigravity": {"systemPrompt": {"append": true}, "mcp": {"http": false}},
        }))
        .unwrap();
        assert!(meta_flag(
            Some(&meta),
            &["antigravity", "systemPrompt", "append"]
        ));
        assert!(!meta_flag(Some(&meta), &["antigravity", "mcp", "http"]));
        assert!(!meta_flag(Some(&meta), &["antigravity", "missing"]));
        assert!(!meta_flag(None, &["antigravity"]));
        assert_eq!(
            meta_get(Some(&meta), &["antigravity", "systemPrompt", "append"]),
            Some(&json!(true))
        );
    }
}
