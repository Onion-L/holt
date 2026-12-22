//! Report model tests: MCP rows and their loading state, rule provenance,
//! history grouping, the title and badge copy, the garden stones and totals,
//! and the narrow/wide scroll index.

use std::sync::Arc;

use gpui::TestAppContext;
use serde_json::json;

use super::*;
use crate::chat_usage::tests::common::{ctx_entry, decode, rich_snapshot};

/// The report's MCP tool rows name their loading state; an unclassified
/// row carries no marker.
#[test]
fn mcp_report_rows_carry_their_loading_state() {
    let _locale = crate::i18n::tests::locale_lock();
    let snapshot = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        cwd: None,
        preview: false,
        loading_mcp_servers: Vec::new(),
        entries: vec![holt_proto::ChatContextEntry {
            id: "mcp-0".into(),
            kind: holt_proto::ChatContextEntryKind::McpServer,
            name: Some("srv".into()),
            content: String::new(),
            estimated_tokens: 100,
            children: vec![
                holt_proto::ChatContextEntry {
                    id: "mcp-0-tool-0".into(),
                    kind: holt_proto::ChatContextEntryKind::Tool,
                    name: Some("mcp__srv__echo".into()),
                    content: "schema".into(),
                    estimated_tokens: 60,
                    children: Vec::new(),
                    tool_loading_state: Some(holt_proto::ToolLoadingState::Loaded),
                },
                holt_proto::ChatContextEntry {
                    id: "mcp-0-tool-1".into(),
                    kind: holt_proto::ChatContextEntryKind::Tool,
                    name: Some("mcp__srv__fail".into()),
                    content: "catalog".into(),
                    estimated_tokens: 30,
                    children: Vec::new(),
                    tool_loading_state: Some(holt_proto::ToolLoadingState::Deferred),
                },
                holt_proto::ChatContextEntry {
                    id: "mcp-0-tool-2".into(),
                    kind: holt_proto::ChatContextEntryKind::Tool,
                    name: Some("mcp__srv__plain".into()),
                    content: "schema".into(),
                    estimated_tokens: 10,
                    children: Vec::new(),
                    tool_loading_state: None,
                },
            ],
            tool_loading_state: None,
        }],
    };
    let report = ContextUsagePanel::build_report(
        &snapshot,
        &Occupancy {
            tokens: 100,
            window: None,
            estimated: false,
        },
        &KansoPalette::from_theme(&Theme::default()),
    );
    let group = report
        .groups
        .iter()
        .flat_map(|g| g.rows.iter())
        .find(|row| row.id == "mcp-0")
        .expect("the MCP row");
    assert_eq!(
        group.sub.as_deref(),
        Some(
            t!(
                "conversation_transcript.usage.report.mcp_loaded_ratio",
                loaded = 1,
                total = 3
            )
            .as_ref()
        )
    );
    let children: Vec<(&str, Option<&str>)> = group
        .children
        .iter()
        .map(|item| {
            (
                item.title.as_str(),
                item.badge.as_ref().map(|(label, _)| label.as_str()),
            )
        })
        .collect();
    assert!(
        children.contains(&(
            "echo",
            Some(t!("conversation_transcript.usage.report.tool_loaded").as_ref())
        )),
        "{children:?}"
    );
    assert!(
        children.contains(&(
            "fail",
            Some(t!("conversation_transcript.usage.report.tool_deferred").as_ref())
        )),
        "{children:?}"
    );
    assert!(children.contains(&("plain", None)), "{children:?}");
}

#[test]
fn the_context_report_distinguishes_preview_from_a_captured_request() {
    let _locale = crate::i18n::tests::locale_lock();
    let mut snapshot = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        cwd: None,
        ..Default::default()
    };
    assert_eq!(
        ContextUsagePanel::request_badge(&snapshot),
        t!("conversation_transcript.usage.report.latest_badge")
    );
    snapshot.preview = true;
    assert_eq!(
        ContextUsagePanel::request_badge(&snapshot),
        t!("conversation_transcript.usage.report.next_badge")
    );
}

#[test]
fn the_report_names_mcp_servers_and_skills_independently() {
    let _locale = crate::i18n::tests::locale_lock();
    let entry = |kind: holt_proto::ChatContextEntryKind, name: &str| holt_proto::ChatContextEntry {
        id: "entry".into(),
        kind,
        name: Some(name.into()),
        content: String::new(),
        estimated_tokens: 0,
        children: Vec::new(),
        tool_loading_state: None,
    };
    let mcp = entry(holt_proto::ChatContextEntryKind::McpServer, "figma");
    assert_eq!(ContextUsagePanel::entry_title(&mcp), "MCP · figma");
    let skill = entry(holt_proto::ChatContextEntryKind::Skill, "grill");
    assert_eq!(ContextUsagePanel::entry_title(&skill), "grill");
    let mut skills = entry(holt_proto::ChatContextEntryKind::Skills, "unused");
    skills.name = None;
    skills.children = vec![skill];
    assert_eq!(
        ContextUsagePanel::entry_title(&skills),
        t!("conversation_transcript.usage.report.skills", count = 1)
    );
}

/// An MCP bootstrap pair (a tool call and its result with no user message
/// ahead of it) forms the conversation's pre-group. It must not eat
/// "Turn 1": only real user messages advance the turn counter.
#[test]
fn a_bootstrap_pair_before_the_first_user_message_does_not_eat_turn_one() {
    let _locale = crate::i18n::tests::locale_lock();
    let message = |id: &str, kind: holt_proto::ChatContextEntryKind, content: &str| {
        holt_proto::ChatContextEntry {
            id: id.into(),
            kind,
            name: None,
            content: content.into(),
            estimated_tokens: 1,
            children: Vec::new(),
            tool_loading_state: None,
        }
    };
    use holt_proto::ChatContextEntryKind as Kind;
    let snapshot = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        cwd: None,
        preview: false,
        loading_mcp_servers: Vec::new(),
        entries: vec![
            message("message-0", Kind::AssistantMessage, "bootstrap tool call"),
            message("message-1", Kind::ToolResult, "bootstrap tool result"),
            message("message-2", Kind::UserMessage, "first prompt"),
            message("message-3", Kind::AssistantMessage, "first answer"),
            message("message-4", Kind::UserMessage, "second prompt"),
        ],
    };
    let report = ContextUsagePanel::build_report(
        &snapshot,
        &Occupancy {
            tokens: 5,
            window: None,
            estimated: false,
        },
        &KansoPalette::from_theme(&Theme::default()),
    );
    let session = report
        .groups
        .iter()
        .find(|g| g.id == "session")
        .expect("the session group builds");
    let files = session
        .rows
        .iter()
        .find(|row| row.id == "files")
        .expect("tool results route to Files & Tools");
    assert_eq!(files.children.len(), 1);
    assert_eq!(files.children[0].id, "message-1");
    let dialogue = session
        .rows
        .iter()
        .find(|row| row.id == "dialogue")
        .expect("dialogue row builds");
    let titles: Vec<&str> = dialogue
        .children
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(
        titles[0],
        t!("conversation_transcript.usage.report.before_first_user_message"),
        "{titles:?}"
    );
    assert_eq!(
        titles[1],
        t!("conversation_transcript.usage.report.turn", index = 1),
        "the first real user message is Turn 1: {titles:?}"
    );
    assert_eq!(
        titles[2],
        t!("conversation_transcript.usage.report.turn", index = 2),
        "{titles:?}"
    );
}

/// A newer engine's entry kind must degrade to a generic report row —
/// one unknown kind must never fail the whole frame's decode and take
/// the usage numbers down with the report.
#[test]
fn an_unknown_entry_kind_degrades_to_a_generic_row_not_a_failed_frame() {
    let _locale = crate::i18n::tests::locale_lock();
    let usage = decode(json!({
        "gross": 100,
        "byKind": {"turn": {"input": 100}},
        "recordCount": 1,
        "occupancy": {"tokens": 100, "contextWindow": 1000, "estimated": false},
        "context": {
            "model": "gpt-test",
            "preview": false,
            "entries": [
                {
                    "id": "future",
                    "kind": "someFutureKind",
                    "name": "future entry",
                    "content": "opaque",
                    "estimatedTokens": 5
                }
            ]
        }
    }));
    assert_eq!(usage.gross, 100, "the numbers survive the unknown kind");
    let snapshot = usage.context.as_ref().unwrap();
    assert_eq!(
        snapshot.entries[0].kind,
        holt_proto::ChatContextEntryKind::Unknown
    );
    // The report shows the entry by its carried name instead of dropping
    // it — under Session -> Dialogue, inside the pre-first-user-message group.
    let report = ContextUsagePanel::build_report(
        snapshot,
        &Occupancy {
            tokens: 100,
            window: Some(1000),
            estimated: false,
        },
        &KansoPalette::from_theme(&Theme::default()),
    );
    let dialogue = report
        .groups
        .iter()
        .flat_map(|g| g.rows.iter())
        .find(|row| row.id == "dialogue")
        .expect("the dialogue row builds");
    let leaves: Vec<&str> = dialogue
        .children
        .iter()
        .flat_map(|group| group.children.iter())
        .map(|item| item.title.as_str())
        .collect();
    assert!(leaves.contains(&"future entry"), "{leaves:?}");
}

#[test]
fn the_garden_splits_session_tools_aggregates_rules_and_caps_free() {
    use holt_proto::ChatContextEntryKind as Kind;
    let _locale = crate::i18n::tests::locale_lock();
    let entry =
        |id: &str, kind: Kind, name: Option<&str>, tokens: u64| holt_proto::ChatContextEntry {
            id: id.into(),
            kind,
            name: name.map(str::to_string),
            content: "body".into(),
            estimated_tokens: tokens,
            children: Vec::new(),
            tool_loading_state: None,
        };
    let snapshot = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        cwd: Some("/workspace".into()),
        preview: false,
        loading_mcp_servers: Vec::new(),
        entries: vec![
            entry("system", Kind::SystemPrompt, None, 1_500),
            entry(
                "rule-0",
                Kind::ProjectInstructions,
                Some("/workspace/AGENTS.md"),
                500,
            ),
            entry("msg-bash", Kind::ToolResult, Some("bash"), 50_000),
            entry("msg-read", Kind::ToolResult, Some("read"), 12_000),
            entry("msg-user", Kind::UserMessage, None, 4_000),
        ],
    };
    let palette = KansoPalette::from_theme(&Theme::default());
    let with_window = ContextUsagePanel::build_report(
        &snapshot,
        &Occupancy {
            tokens: 68_000,
            window: Some(1_000_000),
            estimated: false,
        },
        &palette,
    );
    let stone_ids: Vec<&str> = with_window.stones.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        stone_ids,
        vec!["shell", "files", "dialogue", "sys_rules", "free"]
    );
    let sys_rules = with_window
        .stone_by_id("sys_rules")
        .expect("sys_rules stone");
    assert_eq!(sys_rules.tokens, 2_000);
    let free = with_window.stone_by_id("free").expect("free stone");
    assert_eq!(free.tokens, 932_000);
    // Free headroom is visually capped (around <= 17% of chart area).
    let used_weight: f32 = with_window
        .stones
        .iter()
        .filter(|s| !s.is_free)
        .map(|s| s.visual_weight)
        .sum();
    let free_share = free.visual_weight / (used_weight + free.visual_weight);
    assert!(free_share <= 0.18, "free_share={free_share}");

    // Session rows sort descending by tokens (Shell 50k > Files 12k > Dialogue 4k).
    let session_ids: Vec<&str> = with_window.groups[0]
        .rows
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(session_ids, vec!["shell", "files", "dialogue"]);

    // Without a known window, no Free stone is emitted.
    let without_window = ContextUsagePanel::build_report(
        &snapshot,
        &Occupancy {
            tokens: 68_000,
            window: None,
            estimated: false,
        },
        &palette,
    );
    assert!(without_window.stone_by_id("free").is_none());
}

/// The classification compares engine-side strings only: a rule off the
/// cwd's ancestor chain is user-level even when the UI machine's `HOME`
/// says nothing about the engine's paths (a remote engine's `/home/...`
/// must not be judged by the local `$HOME`).
#[test]
fn rules_off_the_cwd_chain_are_user_rules_regardless_of_the_local_home() {
    assert!(is_user_rule_path(
        "/remote/home/dev/.claude/CLAUDE.md",
        Some("/remote/work/project")
    ));
    // The same path ON the chain (an AGENTS.md the walk picked up above
    // the chat's folder) stays a project rule.
    assert!(!is_user_rule_path(
        "/remote/home/AGENTS.md",
        Some("/remote/home/work/project")
    ));
    // A walk-less chat keeps the project grouping.
    assert!(!is_user_rule_path("/repo/AGENTS.md", None));
}

#[gpui::test]
fn the_context_report_expands_prompt_tools_and_history(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| cx.set_global(Theme::default()));
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.chat_usage = Some(ChatUsage {
            context: Some(Arc::new(holt_proto::ChatContextSnapshot {
                model: "gpt-test".into(),
                cwd: None,
                preview: false,
                loading_mcp_servers: Vec::new(),
                entries: vec![
                    holt_proto::ChatContextEntry {
                        id: "system".into(),
                        kind: holt_proto::ChatContextEntryKind::SystemPrompt,
                        name: None,
                        content: "actual system text".into(),
                        estimated_tokens: 20,
                        children: Vec::new(),
                        tool_loading_state: None,
                    },
                    holt_proto::ChatContextEntry {
                        id: "project-instructions-0".into(),
                        kind: holt_proto::ChatContextEntryKind::ProjectInstructions,
                        name: Some("/workspace/AGENTS.md".into()),
                        content: "project rules body".into(),
                        estimated_tokens: 5,
                        children: Vec::new(),
                        tool_loading_state: None,
                    },
                    holt_proto::ChatContextEntry {
                        id: "tools".into(),
                        kind: holt_proto::ChatContextEntryKind::ToolDefinitions,
                        name: None,
                        content: String::new(),
                        estimated_tokens: 5,
                        children: vec![holt_proto::ChatContextEntry {
                            id: "tool-0".into(),
                            kind: holt_proto::ChatContextEntryKind::Tool,
                            name: Some("read".into()),
                            content: "actual read schema".into(),
                            estimated_tokens: 5,
                            children: Vec::new(),
                            tool_loading_state: None,
                        }],
                        tool_loading_state: None,
                    },
                    holt_proto::ChatContextEntry {
                        id: "message-0".into(),
                        kind: holt_proto::ChatContextEntryKind::UserMessage,
                        name: None,
                        content: "actual user text".into(),
                        estimated_tokens: 3,
                        children: Vec::new(),
                        tool_loading_state: None,
                    },
                    holt_proto::ChatContextEntry {
                        id: "message-1".into(),
                        kind: holt_proto::ChatContextEntryKind::AssistantMessage,
                        name: None,
                        content: "actual assistant text".into(),
                        estimated_tokens: 4,
                        children: Vec::new(),
                        tool_loading_state: None,
                    },
                ],
            })),
            ..Default::default()
        });
        cx.notify();
    });
    let window = cx.add_window({
        let state = state.clone();
        move |_, cx| ContextUsagePanel::new(state, cx)
    });
    let mut visual = gpui::VisualTestContext::from_window(*window, cx);
    visual.simulate_resize(gpui::size(px(1920.0), px(1600.0)));
    window
        .update(cx, |panel, _, _| {
            let snapshot = panel.snapshot.as_ref().expect("snapshot");
            let palette = KansoPalette::from_theme(&Theme::default());
            let report = ContextUsagePanel::build_report(snapshot, &panel.occupancy, &palette);
            assert!(
                !report
                    .groups
                    .iter()
                    .flat_map(|g| g.rows.iter())
                    .any(|row| row.id == "project-instructions-0"),
                "rules must render only inside their aggregated row"
            );
            let system = report
                .groups
                .iter()
                .flat_map(|g| g.rows.iter())
                .find(|row| row.id == "system")
                .expect("system row");
            assert_eq!(system.content, snapshot.entries[0].content);
        })
        .unwrap();
    // Rows start collapsed at rest beneath the Kanso garden and Session /
    // Setup & rules groups; nothing leaks out until clicked.
    assert!(visual.debug_bounds("context-usage-garden").is_some());
    assert!(visual.debug_bounds("context-usage-group-session").is_some());
    assert!(visual.debug_bounds("context-usage-group-setup").is_some());
    assert!(visual.debug_bounds("context-entry-system").is_some());
    assert!(visual.debug_bounds("context-entry-tools").is_some());
    assert!(visual.debug_bounds("context-entry-rules").is_some());
    assert!(visual.debug_bounds("context-entry-dialogue").is_some());
    assert!(visual.debug_bounds("context-content-system").is_none());
    assert!(visual.debug_bounds("context-entry-tool-0").is_none());
    assert!(visual.debug_bounds("context-entry-rule-project").is_none());
    assert!(
        visual
            .debug_bounds("context-entry-turn-message-0")
            .is_none()
    );
    assert!(visual.debug_bounds("context-entry-message-0").is_none());
    assert!(visual.debug_bounds("context-content-tool-0").is_none());
    assert!(visual.debug_bounds("context-content-message-0").is_none());

    // Clicking a top-level row toggles it open and closed.
    let system = visual.debug_bounds("context-entry-system").unwrap();
    visual.simulate_click(system.center(), Default::default());
    assert!(visual.debug_bounds("context-content-system").is_some());
    visual.simulate_click(system.center(), Default::default());
    assert!(visual.debug_bounds("context-content-system").is_none());

    // Clicking a stone on the Voronoi garden selects it and toggles its
    // synchronized row below.
    let dialogue_pt = cx.read(|cx| {
        let panel = window.read(cx).unwrap();
        let bounds = panel.garden_bounds.get();
        let cache = panel.voronoi_cache.borrow();
        let cell = cache
            .as_ref()
            .expect("painted Voronoi cache")
            .cells
            .iter()
            .find(|c| c.id == "dialogue")
            .expect("dialogue stone");
        point(
            bounds.origin.x + px(cell.centroid.0),
            bounds.origin.y + px(cell.centroid.1),
        )
    });
    visual.simulate_click(dialogue_pt, Default::default());
    assert_eq!(
        cx.read(|cx| window.read(cx).unwrap().selected_stone.clone()),
        Some("dialogue".to_string())
    );
    assert!(
        visual
            .debug_bounds("context-entry-turn-message-0")
            .is_some()
    );
    visual.simulate_click(dialogue_pt, Default::default());
    assert_eq!(
        cx.read(|cx| window.read(cx).unwrap().selected_stone.clone()),
        None
    );
    assert!(
        visual
            .debug_bounds("context-entry-turn-message-0")
            .is_none()
    );

    // Expanding Tools -> child item reveals the tool schema.
    let tools = visual.debug_bounds("context-entry-tools").unwrap();
    visual.simulate_click(tools.center(), Default::default());
    let tool = visual.debug_bounds("context-entry-tool-0").unwrap();
    visual.simulate_click(tool.center(), Default::default());
    assert!(visual.debug_bounds("context-content-tool-0").is_some());

    // Expanding Rules -> child item reveals the project rule body.
    let rules = visual.debug_bounds("context-entry-rules").unwrap();
    visual.simulate_click(rules.center(), Default::default());
    let rule = visual.debug_bounds("context-entry-rule-project").unwrap();
    visual.simulate_click(rule.center(), Default::default());
    assert!(
        visual
            .debug_bounds("context-content-rule-project")
            .is_some()
    );

    // Expanding Dialogue -> Turn -> message reveals the message body.
    let dialogue = visual.debug_bounds("context-entry-dialogue").unwrap();
    visual.simulate_click(dialogue.center(), Default::default());
    let turn = visual.debug_bounds("context-entry-turn-message-0").unwrap();
    visual.simulate_click(turn.center(), Default::default());
    assert!(visual.debug_bounds("context-entry-message-0").is_some());
    assert!(visual.debug_bounds("context-entry-message-1").is_some());

    let message = visual.debug_bounds("context-entry-message-0").unwrap();
    visual.simulate_click(message.center(), Default::default());
    assert!(visual.debug_bounds("context-content-message-0").is_some());

    // Switching down to the 520px narrow pane preserves both garden and rows.
    visual.simulate_resize(gpui::size(px(520.0), px(800.0)));
    assert!(visual.debug_bounds("context-usage-garden").is_some());
    assert!(visual.debug_bounds("context-entry-dialogue").is_some());
}

#[test]
fn scroll_indices_match_narrow_and_wide_tree_shapes() {
    let _locale = crate::i18n::tests::locale_lock();
    let palette = KansoPalette::from_theme(&Theme::dark());
    let report = ContextUsagePanel::build_report(
        &rich_snapshot(),
        &Occupancy {
            tokens: 5000,
            window: Some(1_000_000),
            estimated: false,
        },
        &palette,
    );
    assert_eq!(report.scroll_index_for("conversation", true), Some(0));
    assert_eq!(report.scroll_index_for("conversation", false), Some(2));
    let session_rows = report.groups[0].rows.len();
    let setup_first_row_wide = 1 + session_rows + 1;
    assert_eq!(
        report.scroll_index_for("system", true),
        Some(setup_first_row_wide)
    );
    let mut expected = 0usize;
    for group in &report.groups {
        let header_index = expected;
        expected += 1;
        for row in &group.rows {
            let wide = report.scroll_index_for(&row.id, true).expect("row index");
            assert_eq!(wide, expected, "wide index for {}", row.id);
            assert_eq!(
                report.scroll_index_for(&row.id, false),
                Some(wide + 2),
                "narrow index for {}",
                row.id
            );
            expected += 1;
        }
        if group.id == "session" {
            assert_eq!(
                report.scroll_index_for("conversation", true),
                Some(header_index)
            );
        }
    }
    assert_eq!(report.scroll_index_for("no-such-row", true), None);
    assert_eq!(report.scroll_index_for("no-such-row", false), None);
}

#[test]
fn boundary_reports_handle_empty_unknown_window_extremes_and_single_stones() {
    let _locale = crate::i18n::tests::locale_lock();
    let palette = KansoPalette::from_theme(&Theme::dark());
    let empty = holt_proto::ChatContextSnapshot::default();
    for occupancy in [
        Occupancy {
            tokens: 0,
            window: None,
            estimated: false,
        },
        Occupancy {
            tokens: 0,
            window: Some(0),
            estimated: false,
        },
        Occupancy {
            tokens: 0,
            window: Some(1000),
            estimated: true,
        },
    ] {
        let report = ContextUsagePanel::build_report(&empty, &occupancy, &palette);
        assert_eq!(report.entries_total, 0);
        assert!(report.groups.is_empty());
        assert!(report.stones.is_empty());
        assert_eq!(report.model_label, "—");
    }
    let rich = rich_snapshot();
    let unknown = ContextUsagePanel::build_report(
        &rich,
        &Occupancy {
            tokens: 5000,
            window: None,
            estimated: false,
        },
        &palette,
    );
    assert!(unknown.free_tokens.is_none());
    assert!(unknown.stone_by_id("free").is_none());
    assert!(!unknown.stones.is_empty());
    let zero_window = ContextUsagePanel::build_report(
        &rich,
        &Occupancy {
            tokens: 5000,
            window: Some(0),
            estimated: false,
        },
        &palette,
    );
    assert!(zero_window.free_tokens.is_none());
    assert!(zero_window.stone_by_id("free").is_none());
    for (tokens, window) in [
        (1u64, 1_000_000u64),
        (999_999u64, 1_000_000u64),
        (u64::MAX - 1, u64::MAX),
        (0u64, u64::MAX),
    ] {
        let occupancy = Occupancy {
            tokens,
            window: Some(window),
            estimated: false,
        };
        let report = ContextUsagePanel::build_report(&rich, &occupancy, &palette);
        assert!(!report.stones.is_empty());
        assert!(
            report
                .stones
                .iter()
                .all(|stone| stone.visual_weight.is_finite())
        );
        let pct = percent(tokens as f64 / window as f64);
        assert!(pct.ends_with('%') && !pct.contains("NaN"), "{pct}");
        let inputs: Vec<voronoi::VoronoiInput> = report
            .stones
            .iter()
            .map(|stone| voronoi::VoronoiInput {
                id: stone.id.clone(),
                visual_weight: stone.visual_weight,
                is_free: stone.is_free,
            })
            .collect();
        let cells = voronoi::compute_weighted_voronoi(&inputs, 472.0, 210.0);
        assert!(cells.iter().all(|cell| cell.inradius.is_finite()));
    }
    let single = holt_proto::ChatContextSnapshot {
        model: "only".into(),
        entries: vec![ctx_entry(
            "system",
            holt_proto::ChatContextEntryKind::SystemPrompt,
            None,
            500,
            "system",
            Vec::new(),
        )],
        ..Default::default()
    };
    let single_report = ContextUsagePanel::build_report(
        &single,
        &Occupancy {
            tokens: 500,
            window: Some(1000),
            estimated: false,
        },
        &palette,
    );
    let ids: Vec<&str> = single_report.stones.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["sys_rules", "free"]);
    let cells = voronoi::compute_weighted_voronoi(
        &single_report
            .stones
            .iter()
            .map(|stone| voronoi::VoronoiInput {
                id: stone.id.clone(),
                visual_weight: stone.visual_weight,
                is_free: stone.is_free,
            })
            .collect::<Vec<_>>(),
        472.0,
        210.0,
    );
    assert_eq!(cells.len(), 2);
    let many = holt_proto::ChatContextSnapshot {
        model: "many".into(),
        entries: vec![
            ctx_entry(
                "system",
                holt_proto::ChatContextEntryKind::SystemPrompt,
                None,
                1,
                "s",
                Vec::new(),
            ),
            ctx_entry(
                "tools",
                holt_proto::ChatContextEntryKind::ToolDefinitions,
                None,
                1,
                "",
                Vec::new(),
            ),
            ctx_entry(
                "rule-0",
                holt_proto::ChatContextEntryKind::ProjectInstructions,
                Some("/w/AGENTS.md"),
                1,
                "r",
                Vec::new(),
            ),
            ctx_entry(
                "skills",
                holt_proto::ChatContextEntryKind::Skills,
                None,
                1,
                "",
                Vec::new(),
            ),
            ctx_entry(
                "mcp-0",
                holt_proto::ChatContextEntryKind::McpServer,
                Some("srv"),
                1,
                "",
                Vec::new(),
            ),
            ctx_entry(
                "message-bash",
                holt_proto::ChatContextEntryKind::ToolResult,
                Some("bash"),
                1,
                "b",
                Vec::new(),
            ),
            ctx_entry(
                "message-read",
                holt_proto::ChatContextEntryKind::ToolResult,
                Some("read"),
                1,
                "r",
                Vec::new(),
            ),
            ctx_entry(
                "message-0",
                holt_proto::ChatContextEntryKind::UserMessage,
                None,
                1,
                "u",
                Vec::new(),
            ),
        ],
        ..Default::default()
    };
    let many_report = ContextUsagePanel::build_report(
        &many,
        &Occupancy {
            tokens: 8,
            window: Some(1_000_000),
            estimated: false,
        },
        &palette,
    );
    assert_eq!(many_report.stones.len(), 7);
    let cells = voronoi::compute_weighted_voronoi(
        &many_report
            .stones
            .iter()
            .map(|stone| voronoi::VoronoiInput {
                id: stone.id.clone(),
                visual_weight: stone.visual_weight,
                is_free: stone.is_free,
            })
            .collect::<Vec<_>>(),
        300.0,
        180.0,
    );
    assert_eq!(cells.len(), many_report.stones.len());
    assert!(cells.iter().all(|cell| cell.polygon.len() >= 3));
}

#[test]
fn usage_copy_has_localized_fallbacks_and_consistent_terminology() {
    let _locale = crate::i18n::tests::locale_lock();
    assert_eq!(
        t!("conversation_transcript.usage.report.project_instructions"),
        "Project instructions"
    );
    assert_eq!(
        t!(
            "conversation_transcript.usage.report.project_instructions",
            locale = "zh-CN"
        ),
        "项目指令"
    );
    assert_eq!(
        t!(
            "conversation_transcript.usage.report.mcp_server",
            server = "figma"
        ),
        "MCP · figma"
    );
    assert_eq!(
        t!(
            "conversation_transcript.usage.report.mcp_server",
            server = "figma",
            locale = "zh-CN"
        ),
        "MCP · figma"
    );
    assert_eq!(
        t!(
            "conversation_transcript.usage.category.system_prompt",
            locale = "zh-CN"
        ),
        "系统提示词"
    );
    assert_eq!(
        t!(
            "conversation_transcript.usage.report.system_prompt",
            locale = "zh-CN"
        ),
        "系统提示词"
    );
    assert_eq!(
        t!(
            "conversation_transcript.usage.report.free_stone",
            locale = "zh-CN"
        ),
        "余量"
    );
    assert_eq!(
        t!(
            "conversation_transcript.usage.report.stone_free_pct",
            percent = "5%",
            locale = "zh-CN"
        ),
        "余量 5%"
    );
    rust_i18n::set_locale("zh-CN");
    let instructions = ctx_entry(
        "project-instructions",
        holt_proto::ChatContextEntryKind::ProjectInstructions,
        None,
        1,
        "",
        Vec::new(),
    );
    assert_eq!(ContextUsagePanel::entry_title(&instructions), "项目指令");
    let mcp = ctx_entry(
        "mcp",
        holt_proto::ChatContextEntryKind::McpServer,
        Some("figma"),
        1,
        "",
        Vec::new(),
    );
    assert_eq!(ContextUsagePanel::entry_title(&mcp), "MCP · figma");
    let mcp_unnamed = ctx_entry(
        "mcp",
        holt_proto::ChatContextEntryKind::McpServer,
        None,
        1,
        "",
        Vec::new(),
    );
    assert_eq!(ContextUsagePanel::entry_title(&mcp_unnamed), "MCP");
    crate::i18n::tests::reset_locale();
}

#[test]
fn stone_for_section_maps_multi_row_stones() {
    assert_eq!(stone_for_section("system", "unknown"), "sys_rules");
    assert_eq!(stone_for_section("rules", "rules"), "sys_rules");
    assert_eq!(stone_for_section("skills", "skills"), "sys_rules");
    assert_eq!(stone_for_section("mcp-0", "mcp-0"), "mcp");
    assert_eq!(stone_for_section("mcp-3", "mcp-3"), "mcp");
    assert_eq!(stone_for_section("tools", "tools"), "tools");
    assert_eq!(stone_for_section("shell", "shell"), "shell");
}
