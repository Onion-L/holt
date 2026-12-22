//! Card and ring tests: occupancy from the frame, the estimated mark and
//! cache hit rate, category shares and colors across MCP loading states, and
//! the ring with its pinned card.

use std::sync::Arc;

use gpui::{Entity, TestAppContext};
use serde_json::json;

use super::*;
use crate::chat_usage::tests::common::{decode, frame};

#[test]
fn occupancy_folds_the_frame_and_a_blank_frame_stays_empty() {
    let _locale = crate::i18n::tests::locale_lock();
    let usage = decode(json!({
        "occupancy": {"tokens": 700, "contextWindow": 1000, "estimated": false}
    }));
    let occupancy = occupancy_of(&usage);
    assert_eq!(occupancy.tokens, 700);
    assert_eq!(occupancy.window, Some(1000));
    assert!(!occupancy.estimated);
    assert!((occupancy.fraction() - 0.7).abs() < 1e-6);

    // A custom model's window is withheld: an empty ring arc rather than
    // a fabricated one.
    let unknown = Occupancy {
        window: None,
        ..occupancy
    };
    assert_eq!(unknown.fraction(), 0.0);

    // A blank frame yields no fraction and no NaN — the ring just stays
    // empty.
    let blank = occupancy_of(&ChatUsage::default());
    assert_eq!(
        blank,
        Occupancy {
            tokens: 0,
            window: None,
            estimated: false
        }
    );
    assert_eq!(blank.fraction(), 0.0);
}

#[test]
fn estimated_mark_prefixes_estimated_occupancy_only() {
    assert_eq!(estimated_mark(true), "≈");
    assert_eq!(estimated_mark(false), "");
}

#[test]
fn cache_hit_rate_reads_the_turn_records() {
    let _locale = crate::i18n::tests::locale_lock();
    // reads / (uncached input + reads); the write and the other kinds
    // stay out of both sides.
    let usage = decode(json!({
        "gross": 1000,
        "byKind": {
            "turn": {"input": 560, "output": 40, "cacheRead": 200, "cacheWrite": 100},
            "title": {"input": 1000, "output": 0}
        },
        "recordCount": 2
    }));
    let rate = cache_hit_rate(&usage).unwrap();
    assert!((rate - 200.0 / 760.0).abs() < 1e-9);

    // No turn records, or turns without prompt tokens — nothing to state.
    assert_eq!(cache_hit_rate(&ChatUsage::default()), None);
    let mut cold = ChatUsage::default();
    cold.by_kind
        .insert("turn".to_string(), holt_proto::ChatUsageTokens::default());
    assert_eq!(cache_hit_rate(&cold), None);
}

#[test]
fn category_colors_stay_distinct_and_follow_appearance() {
    // The fixed hues stay pairwise distinct in both appearances.
    let keys = ["system", "tools", "rules", "skills", "mcp"];
    for theme in [Theme::dark(), Theme::light()] {
        let colors: Vec<Hsla> = keys.iter().map(|key| category_color(key, &theme)).collect();
        for (i, left) in colors.iter().enumerate() {
            for right in &colors[i + 1..] {
                assert_ne!(left, right);
            }
        }
        assert_eq!(category_color("other", &theme), theme.text_faint);
    }
    assert_ne!(
        category_color("tools", &Theme::dark()),
        category_color("tools", &Theme::light())
    );
}

/// Conversation rides the selected accent (user request), so it asserts
/// equality rather than a fixed hue. It coincides with a fixed hue when    /// the user picks the preset that hue is drawn from — Holt is tools'
/// hue, Pink is mcp's — and that coincidence is the accepted trade. Every
/// preset is checked: each of the two coincidences is asserted to be the
/// only one for its preset, and every other preset keeps conversation
/// distinct from all five fixed hues.
#[test]
fn conversation_follows_the_selected_accent() {
    for theme in [Theme::dark(), Theme::light()] {
        assert_eq!(category_color("conversation", &theme), theme.accent);
    }
    // `category_color` draws tools and mcp from these two presets.
    let coinciding = [(AccentColor::Holt, "tools"), (AccentColor::Pink, "mcp")];
    let keys = ["system", "tools", "rules", "skills", "mcp"];
    for accent in AccentColor::ALL {
        for theme in [
            Theme::dark_with_accent(accent),
            Theme::light_with_accent(accent),
        ] {
            let conversation = category_color("conversation", &theme);
            assert_eq!(conversation, theme.accent);
            let coincides: Vec<&str> = keys
                .into_iter()
                .filter(|key| category_color(key, &theme) == conversation)
                .collect();
            let expected: Vec<&str> = coinciding
                .into_iter()
                .filter(|&(preset, _)| preset == accent)
                .map(|(_, key)| key)
                .collect();
            assert_eq!(coincides, expected, "{accent:?}");
        }
    }
}

/// Loaded and deferred MCP tools share one summary category and one
/// position in the card's stacked bar.
#[test]
fn mcp_tokens_combine_loading_states() {
    let _locale = crate::i18n::tests::locale_lock();
    let usage = decode(json!({
        "gross": 0,
        "occupancy": {"tokens": 0, "contextWindow": null, "estimated": false},
        "context": {
            "model": "gpt-test",
            "preview": false,
            "entries": [{
                "id": "mcp-0",
                "kind": "mcpServer",
                "name": "srv",
                "content": "",
                "estimatedTokens": 530,
                "children": [
                    {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 500, "toolLoadingState": "loaded"},
                    {"id": "mcp-0-tool-1", "kind": "tool", "name": "mcp__srv__fail", "content": "catalog", "estimatedTokens": 30, "toolLoadingState": "deferred"}
                ]
            }]
        }
    }));
    let categories = context_categories(&usage, &Theme::default());
    let keys: Vec<&str> = categories.iter().map(|category| category.key).collect();
    assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
    let mcp = categories.iter().find(|c| c.key == "mcp").unwrap();
    assert_eq!(mcp.tokens, 530);
    assert_eq!(mcp.label, t!("conversation_transcript.usage.category.mcp"));
    let skills = keys.iter().position(|key| *key == "skills").unwrap();
    let mcp_at = keys.iter().position(|key| *key == "mcp").unwrap();
    let conversation = keys.iter().position(|key| *key == "conversation").unwrap();
    assert!(skills < mcp_at && mcp_at < conversation);
}

/// A group with no loading states keeps the single MCP row and its old
/// label.
#[test]
fn an_unclassified_mcp_group_keeps_one_mcp_row() {
    let _locale = crate::i18n::tests::locale_lock();
    let usage = decode(json!({
        "gross": 0,
        "occupancy": {"tokens": 0, "contextWindow": null, "estimated": false},
        "context": {
            "model": "gpt-test",
            "preview": false,
            "entries": [{
                "id": "mcp-0",
                "kind": "mcpServer",
                "name": "srv",
                "content": "",
                "estimatedTokens": 70,
                "children": [
                    {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 70}
                ]
            }]
        }
    }));
    let categories = context_categories(&usage, &Theme::default());
    assert_eq!(categories.iter().filter(|c| c.key == "mcp").count(), 1);
    assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
    let mcp = categories.iter().find(|c| c.key == "mcp").unwrap();
    assert_eq!(mcp.tokens, 70);
    assert_eq!(mcp.label, t!("conversation_transcript.usage.category.mcp"));
}

/// A newer engine's unknown state decodes and counts as plain MCP — it
/// never splits the row or fails the frame.
#[test]
fn an_unknown_loading_state_counts_as_plain_mcp() {
    let _locale = crate::i18n::tests::locale_lock();
    let usage = decode(json!({
        "gross": 10,
        "occupancy": {"tokens": 10, "contextWindow": null, "estimated": false},
        "context": {
            "model": "gpt-test",
            "preview": false,
            "entries": [{
                "id": "mcp-0",
                "kind": "mcpServer",
                "name": "srv",
                "content": "",
                "estimatedTokens": 40,
                "children": [
                    {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 40, "toolLoadingState": "someFutureState"}
                ]
            }]
        }
    }));
    assert_eq!(usage.gross, 10, "the numbers survive the unknown state");
    let categories = context_categories(&usage, &Theme::default());
    assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
    assert_eq!(
        categories.iter().find(|c| c.key == "mcp").unwrap().tokens,
        40
    );
}

/// Unknown tokens in a mixed frame keep the whole MCP category generic;
/// known states must not relabel them as loaded.
#[test]
fn a_mixed_unknown_loading_state_keeps_plain_mcp() {
    let _locale = crate::i18n::tests::locale_lock();
    let usage = decode(json!({
        "gross": 10,
        "occupancy": {"tokens": 10, "contextWindow": null, "estimated": false},
        "context": {
            "model": "gpt-test",
            "preview": false,
            "entries": [{
                "id": "mcp-0",
                "kind": "mcpServer",
                "name": "srv",
                "content": "",
                "estimatedTokens": 570,
                "children": [
                    {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__loaded", "content": "schema", "estimatedTokens": 500, "toolLoadingState": "loaded"},
                    {"id": "mcp-0-tool-1", "kind": "tool", "name": "mcp__srv__deferred", "content": "catalog", "estimatedTokens": 30, "toolLoadingState": "deferred"},
                    {"id": "mcp-0-tool-2", "kind": "tool", "name": "mcp__srv__future", "content": "schema", "estimatedTokens": 40, "toolLoadingState": "someFutureState"}
                ]
            }]
        }
    }));
    let categories = context_categories(&usage, &Theme::default());
    assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
    let mcp = categories.iter().find(|c| c.key == "mcp").unwrap();
    assert_eq!(mcp.tokens, 570);
    assert_eq!(mcp.label, t!("conversation_transcript.usage.category.mcp"));
}

/// The MCP row reveals the first server's report section.
#[test]
fn the_mcp_row_reveals_the_first_server() {
    assert_eq!(category_section("mcp"), "mcp-0");
    assert_eq!(category_section("system"), "system");
}

/// The ring and the card both paint, at the geometry the bars claim:
/// the arc is stroked in a paint pass and the bars only exist on a layout
/// pass, so this is where a bad fraction, an unset theme global, or a bar
/// that never measured would surface.
#[gpui::test]
fn the_ring_and_its_card_paint_their_bars(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| cx.set_global(Theme::default()));
    let mut usage = decode(json!({
        "gross": 1000,
        "byKind": {
            "turn": {"input": 560, "output": 40, "cacheRead": 200},
            "title": {"input": 160, "output": 40}
        },
        "recordCount": 3,
        "occupancy": {"tokens": 40000, "contextWindow": 1000000, "estimated": false}
    }));
    usage.context = Some(Arc::new(holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        cwd: None,
        preview: false,
        loading_mcp_servers: Vec::new(),
        entries: vec![
            holt_proto::ChatContextEntry {
                id: "system".into(),
                kind: holt_proto::ChatContextEntryKind::SystemPrompt,
                name: None,
                content: "system".into(),
                estimated_tokens: 10000,
                children: Vec::new(),
                tool_loading_state: None,
            },
            holt_proto::ChatContextEntry {
                id: "tools".into(),
                kind: holt_proto::ChatContextEntryKind::ToolDefinitions,
                name: None,
                content: String::new(),
                estimated_tokens: 10000,
                children: Vec::new(),
                tool_loading_state: None,
            },
            holt_proto::ChatContextEntry {
                id: "message-0".into(),
                kind: holt_proto::ChatContextEntryKind::UserMessage,
                name: None,
                content: "hello".into(),
                estimated_tokens: 20000,
                children: Vec::new(),
                tool_loading_state: None,
            },
        ],
    }));
    let window = cx.add_window(|_, cx| UsagePreview::new(Some(usage), cx));
    let mut visual = gpui::VisualTestContext::from_window(*window, cx);

    let ring = visual.debug_bounds("chat-usage-ring").unwrap();
    assert_eq!((ring.size.width, ring.size.height), (px(20.0), px(20.0)));
    let card = visual.debug_bounds("chat-usage-card").unwrap();
    assert_eq!(card.size.width, px(CARD_WIDTH));

    let track = visual.debug_bounds("usage-context-track").unwrap();
    let fill = visual.debug_bounds("usage-context-fill").unwrap();
    assert_eq!(track.size.height, px(8.0));
    assert_close(fill.size.width / track.size.width, 0.04, "occupancy fill");

    let system_seg = visual
        .debug_bounds("usage-category-segment-system")
        .unwrap();
    let tools_seg = visual.debug_bounds("usage-category-segment-tools").unwrap();
    let conv_seg = visual
        .debug_bounds("usage-category-segment-conversation")
        .unwrap();
    assert_close(
        system_seg.size.width / fill.size.width,
        0.25,
        "system segment",
    );
    assert_close(
        tools_seg.size.width / fill.size.width,
        0.25,
        "tools segment",
    );
    assert_close(
        conv_seg.size.width / fill.size.width,
        0.50,
        "conversation segment",
    );

    assert!(visual.debug_bounds("usage-category-system").is_some());
    assert!(visual.debug_bounds("usage-category-tools").is_some());
    assert!(visual.debug_bounds("usage-category-rules").is_some());
    assert!(visual.debug_bounds("usage-category-skills").is_some());
    assert!(visual.debug_bounds("usage-category-mcp").is_some());
    assert!(visual.debug_bounds("usage-category-conversation").is_some());
}

/// Stateful MCP tools still paint one category and one stacked segment.
#[gpui::test]
fn the_mcp_category_paints_one_segment(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| cx.set_global(Theme::default()));
    let usage = decode(json!({
        "gross": 0,
        "occupancy": {"tokens": 100, "contextWindow": 1000000, "estimated": false},
        "context": {
            "model": "gpt-test",
            "preview": false,
            "entries": [{
                "id": "mcp-0",
                "kind": "mcpServer",
                "name": "srv",
                "content": "",
                "estimatedTokens": 10000,
                "children": [
                    {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 5000, "toolLoadingState": "loaded"},
                    {"id": "mcp-0-tool-1", "kind": "tool", "name": "mcp__srv__fail", "content": "catalog", "estimatedTokens": 5000, "toolLoadingState": "deferred"}
                ]
            }]
        }
    }));
    let window = cx.add_window(|_, cx| UsagePreview::new(Some(usage), cx));
    let mut visual = gpui::VisualTestContext::from_window(*window, cx);
    assert!(visual.debug_bounds("usage-category-mcp").is_some());
    assert!(visual.debug_bounds("usage-category-mcp-deferred").is_none());
    assert!(
        visual
            .debug_bounds("usage-category-segment-mcp")
            .unwrap()
            .size
            .width
            > px(0.0)
    );
    assert!(
        visual
            .debug_bounds("usage-category-segment-mcp-deferred")
            .is_none()
    );
}

/// A fraction of a measured width, within a pixel of layout rounding.
fn assert_close(measured: f32, expected: f32, what: &str) {
    assert!(
        (measured - expected).abs() < 0.02,
        "{what}: {measured} != {expected}"
    );
}

/// A chat with no frame yet (a fresh chat, an older engine) renders no
/// trigger at all — never an empty ring claiming zero occupancy.
#[gpui::test]
fn a_chat_without_a_frame_has_no_ring(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_global(Theme::default()));
    let window = cx.add_window(|_, cx| UsagePreview::new(None, cx));
    let mut visual = gpui::VisualTestContext::from_window(*window, cx);
    assert!(visual.debug_bounds("chat-usage-ring").is_none());
}

/// The ring beside the card, both mounted in a real window.
struct UsagePreview {
    usage: Option<ChatUsage>,
    pickers: Entity<Pickers>,
}

impl UsagePreview {
    fn new(usage: Option<ChatUsage>, cx: &mut Context<Self>) -> Self {
        let state = cx.new(|_| AppState::new());
        let pickers = cx.new(|cx| Pickers::new(state, cx));
        Self { usage, pickers }
    }
}

impl Render for UsagePreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let card = self
            .usage
            .as_ref()
            .map(|usage| card_content(usage, &theme).w(px(CARD_WIDTH)));
        let open = self.pickers.read(cx).context_usage_open();
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .children(ring(self.usage.as_ref(), open, &theme, &self.pickers))
            .children(card)
    }
}

#[gpui::test]
fn the_ring_click_pins_and_unpins_the_usage_popover(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| cx.set_global(Theme::default()));
    let window = cx.add_window(|_, cx| {
        UsagePreview::new(Some(decode(frame(780, Some(1_000_000), false))), cx)
    });
    let mut visual = gpui::VisualTestContext::from_window(*window, cx);
    let ring = visual.debug_bounds("chat-usage-ring").unwrap();
    visual.simulate_click(ring.center(), Default::default());
    window
        .update(cx, |preview, _, cx| {
            assert!(preview.pickers.read(cx).context_usage_open());
        })
        .unwrap();
    visual.simulate_click(ring.center(), Default::default());
    window
        .update(cx, |preview, _, cx| {
            assert!(!preview.pickers.read(cx).context_usage_open());
        })
        .unwrap();
}
