//! Panel tests against a mounted report: reveal and scroll targets, the
//! garden hover and its cached report, the narrow and wide trees, stone and
//! row selection, stale state pruned across snapshots and chat switches,
//! empty and boundary frames, and the copy and color checks that span the
//! card, the report and the summary.

use std::sync::Arc;

use gpui::{Entity, TestAppContext};

use super::*;
use crate::chat_usage::garden::TOOLTIP_MAX_WIDTH;
use crate::chat_usage::view::{row_is_hovered, summary_occupancy_parts};
use card::{ContextCategoryShare, card_display_color, category_color, unreported_gap};
use common::{ReportHost, ctx_entry, rich_snapshot, usage_for};

#[gpui::test]
fn a_reveal_expands_the_section_and_hands_the_scroll_target_over(cx: &mut TestAppContext) {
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
                        content: "system body".into(),
                        estimated_tokens: 2,
                        children: Vec::new(),
                        tool_loading_state: None,
                    },
                    holt_proto::ChatContextEntry {
                        id: "message-0".into(),
                        kind: holt_proto::ChatContextEntryKind::UserMessage,
                        name: None,
                        content: "user text".into(),
                        estimated_tokens: 3,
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
    // Rows start collapsed at rest so revealing `"conversation"` expands
    // the `dialogue` row and spends the pending scroll target.
    assert!(
        visual
            .debug_bounds("context-entry-turn-message-0")
            .is_none()
    );

    window
        .update(cx, |panel, _, cx| {
            panel.reveal_section("conversation", cx);
            assert!(panel.pending_reveal.is_some());
        })
        .unwrap();
    cx.run_until_parked();
    assert!(
        visual
            .debug_bounds("context-entry-turn-message-0")
            .is_some()
    );
    let revealed = cx.read(|cx| window.read(cx).unwrap().pending_reveal.clone());
    assert!(revealed.is_none());

    // A section the snapshot lacks keeps its reveal queued until it shows
    // up (the preview may still be loading).
    window
        .update(cx, |panel, _, cx| panel.reveal_section("mcp-0", cx))
        .unwrap();
    cx.run_until_parked();
    let (pending, expanded) = cx.read(|cx| {
        let panel = window.read(cx).unwrap();
        (
            panel.pending_reveal.clone(),
            panel.expanded.contains("mcp-0"),
        )
    });
    assert_eq!(pending.as_deref(), Some("mcp-0"));
    assert!(expanded);
}

struct MountedReport {
    state: Entity<AppState>,
    window: gpui::WindowHandle<ReportHost>,
    visual: gpui::VisualTestContext,
}

fn mount_report(
    cx: &mut TestAppContext,
    usage: Option<ChatUsage>,
    width: f32,
    height: f32,
) -> MountedReport {
    cx.update(|cx| cx.set_global(Theme::default()));
    let state = cx.new(|_| AppState::new());
    if let Some(usage) = usage {
        state.update(cx, |state, cx| {
            state.chat_usage = Some(usage);
            cx.notify();
        });
    }
    let window = cx.add_window({
        let state = state.clone();
        move |_, cx| ReportHost {
            panel: cx.new(|cx| ContextUsagePanel::new(state, cx)),
        }
    });
    let visual = gpui::VisualTestContext::from_window(*window, cx);
    visual.simulate_resize(gpui::size(px(width), px(height)));
    MountedReport {
        state,
        window,
        visual,
    }
}

fn garden_cell_point(
    cx: &TestAppContext,
    window: &gpui::WindowHandle<ReportHost>,
    cell_id: &str,
) -> gpui::Point<gpui::Pixels> {
    cx.read(|cx| {
        let host = window.read(cx).expect("report host");
        let panel = host.panel.read(cx);
        let bounds = panel.garden_bounds.get();
        let cache = panel.voronoi_cache.borrow();
        let cell = cache
            .as_ref()
            .expect("voronoi cells")
            .cells
            .iter()
            .find(|cell| cell.id == cell_id)
            .unwrap_or_else(|| panic!("cell {cell_id} missing"));
        point(
            bounds.origin.x + px(cell.visual_center.0),
            bounds.origin.y + px(cell.visual_center.1),
        )
    })
}

type PanelSnapshot = (
    Option<String>,
    Option<String>,
    Option<(f32, f32)>,
    HashSet<String>,
    Option<String>,
    Option<String>,
);

fn panel_snapshot(cx: &TestAppContext, window: &gpui::WindowHandle<ReportHost>) -> PanelSnapshot {
    cx.read(|cx| {
        let panel = window.read(cx).expect("report host").panel.read(cx);
        (
            panel.selected_stone.clone(),
            panel.hovered_stone.clone(),
            panel.hover_local,
            panel.expanded.clone(),
            panel.pending_reveal.clone(),
            panel.pending_scroll.clone(),
        )
    })
}

#[gpui::test]
fn garden_hover_shows_clamped_tooltip_and_reuses_cached_report(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let mounted = mount_report(
        cx,
        Some(usage_for(
            rich_snapshot(),
            Occupancy {
                tokens: 5000,
                window: Some(1_000_000),
                estimated: false,
            },
        )),
        520.0,
        900.0,
    );
    let window = mounted.window;
    let mut visual = mounted.visual;
    cx.run_until_parked();
    let garden = visual.debug_bounds("context-usage-garden").unwrap();
    assert!(visual.debug_bounds("context-usage-tooltip").is_none());
    let report_before = cx.read(|cx| {
        window
            .read(cx)
            .unwrap()
            .panel
            .read(cx)
            .report_cache
            .as_ref()
            .unwrap()
            .report
            .clone()
    });

    let shell_point = garden_cell_point(cx, &window, "shell");
    visual.simulate_mouse_move(shell_point, None, Default::default());
    visual.run_until_parked();
    let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
    assert_eq!(hovered.as_deref(), Some("shell"));
    assert!(hover_local.is_some());
    let tooltip = visual
        .debug_bounds("context-usage-tooltip")
        .expect("tooltip");
    assert!(
        tooltip.size.width <= px(TOOLTIP_MAX_WIDTH + 0.5),
        "tooltip width {} exceeded compact cap",
        f32::from(tooltip.size.width)
    );
    assert!(tooltip.left() >= garden.left() - px(0.5));
    assert!(tooltip.right() <= garden.right() + px(0.5));
    assert!(tooltip.top() >= garden.top() - px(0.5));
    assert!(tooltip.bottom() <= garden.bottom() + px(0.5));
    let report_after = cx.read(|cx| {
        window
            .read(cx)
            .unwrap()
            .panel
            .read(cx)
            .report_cache
            .as_ref()
            .unwrap()
            .report
            .clone()
    });
    assert!(
        Arc::ptr_eq(&report_before, &report_after),
        "hover repaints must reuse the cached report model"
    );

    let free_point = garden_cell_point(cx, &window, "free");
    visual.simulate_mouse_move(free_point, None, Default::default());
    visual.run_until_parked();
    let free_tip = visual
        .debug_bounds("context-usage-tooltip")
        .expect("free tooltip");
    assert!(free_tip.size.width <= px(TOOLTIP_MAX_WIDTH + 0.5));
    assert!(free_tip.left() >= garden.left() - px(0.5));
    assert!(free_tip.right() <= garden.right() + px(0.5));
    assert!(free_tip.top() >= garden.top() - px(0.5));
    assert!(free_tip.bottom() <= garden.bottom() + px(0.5));

    let row = visual.debug_bounds("context-entry-system").unwrap();
    visual.simulate_mouse_move(row.center(), None, Default::default());
    visual.run_until_parked();
    let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
    let hovered_row = cx.read(|cx| window.read(cx).unwrap().panel.read(cx).hovered_row.clone());
    assert_eq!(hovered.as_deref(), Some("sys_rules"));
    assert_eq!(hovered_row.as_deref(), Some("system"));
    assert!(row_is_hovered(
        hovered_row.as_deref(),
        hovered.as_deref(),
        "system",
        "sys_rules"
    ));
    assert!(!row_is_hovered(
        hovered_row.as_deref(),
        hovered.as_deref(),
        "rules",
        "sys_rules"
    ));
    assert!(!row_is_hovered(
        hovered_row.as_deref(),
        hovered.as_deref(),
        "skills",
        "sys_rules"
    ));
    assert!(
        hover_local.is_none(),
        "row hover does not show floating tooltip"
    );
    assert!(
        visual.debug_bounds("context-usage-tooltip").is_none(),
        "hovering a list row spotlights its stone without popping a tooltip"
    );

    // Moving back over a stone clears `hovered_row` so constituent rows
    // highlight together when hovering the stone itself.
    let sys_point = garden_cell_point(cx, &window, "sys_rules");
    visual.simulate_mouse_move(sys_point, None, Default::default());
    visual.run_until_parked();
    let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
    let hovered_row = cx.read(|cx| window.read(cx).unwrap().panel.read(cx).hovered_row.clone());
    assert_eq!(hovered.as_deref(), Some("sys_rules"));
    assert!(hovered_row.is_none());
    assert!(hover_local.is_some());
    assert!(row_is_hovered(
        hovered_row.as_deref(),
        hovered.as_deref(),
        "rules",
        "sys_rules"
    ));

    visual.simulate_mouse_move(point(px(2.0), px(2.0)), None, Default::default());
    visual.run_until_parked();
    let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
    let hovered_row = cx.read(|cx| window.read(cx).unwrap().panel.read(cx).hovered_row.clone());
    assert!(hovered.is_none());
    assert!(hovered_row.is_none());
    assert!(hover_local.is_none());
    assert!(visual.debug_bounds("context-usage-tooltip").is_none());
}

#[gpui::test]
fn narrow_and_wide_render_their_selected_tree_and_reveal_scrolls(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let mounted = mount_report(
        cx,
        Some(usage_for(
            rich_snapshot(),
            Occupancy {
                tokens: 5000,
                window: Some(1_000_000),
                estimated: false,
            },
        )),
        900.0,
        320.0,
    );
    let window = mounted.window;
    let mut visual = mounted.visual;
    cx.run_until_parked();
    let summary = visual.debug_bounds("context-usage-summary").unwrap();
    let scroll = visual.debug_bounds("context-usage-scroll").unwrap();
    assert!(
        summary.right() <= scroll.left() + px(1.0),
        "wide summary lives in the left column"
    );
    assert!(scroll.left() > px(0.0));
    window
        .update(cx, |host, _, cx| {
            host.panel
                .update(cx, |panel, cx| panel.reveal_section("rules", cx))
        })
        .unwrap();
    visual.run_until_parked();
    let (selected, expanded, pending, offset_y) = cx.read(|cx| {
        let panel = window.read(cx).unwrap().panel.read(cx);
        (
            panel.selected_stone.clone(),
            panel.expanded.clone(),
            panel.pending_reveal.clone(),
            f32::from(panel.scroll.offset().y),
        )
    });
    assert_eq!(selected.as_deref(), Some("sys_rules"));
    assert!(expanded.contains("rules"));
    assert!(pending.is_none());
    assert!(
        offset_y < 0.0,
        "wide reveal scrolled the right list: {offset_y}"
    );

    visual.simulate_resize(gpui::size(px(520.0), px(320.0)));
    visual.run_until_parked();
    let summary = visual.debug_bounds("context-usage-summary").unwrap();
    let scroll = visual.debug_bounds("context-usage-scroll").unwrap();
    assert!(summary.left() >= scroll.left() - px(0.5));
    assert!(summary.right() <= scroll.right() + px(0.5));
    assert_eq!(scroll.size.width, px(520.0));
    window
        .update(cx, |host, _, cx| {
            host.panel
                .update(cx, |panel, cx| panel.reveal_section("system", cx))
        })
        .unwrap();
    visual.run_until_parked();
    let (selected, expanded, pending, offset_y) = cx.read(|cx| {
        let panel = window.read(cx).unwrap().panel.read(cx);
        (
            panel.selected_stone.clone(),
            panel.expanded.clone(),
            panel.pending_reveal.clone(),
            f32::from(panel.scroll.offset().y),
        )
    });
    assert_eq!(selected.as_deref(), Some("sys_rules"));
    assert!(expanded.contains("system"));
    assert!(pending.is_none());
    assert!(
        offset_y < 0.0,
        "narrow reveal scrolled the list: {offset_y}"
    );
}

#[gpui::test]
fn stone_and_row_selection_stay_in_sync_for_multi_row_stones(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let mounted = mount_report(
        cx,
        Some(usage_for(
            rich_snapshot(),
            Occupancy {
                tokens: 5000,
                window: Some(1_000_000),
                estimated: false,
            },
        )),
        900.0,
        1200.0,
    );
    let window = mounted.window;
    let mut visual = mounted.visual;
    cx.run_until_parked();

    let sys_rules_point = garden_cell_point(cx, &window, "sys_rules");
    visual.simulate_click(sys_rules_point, Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("sys_rules"));
    assert!(expanded.contains("system"));
    assert!(expanded.contains("rules"));
    assert!(expanded.contains("skills"));
    assert!(visual.debug_bounds("context-content-system").is_some());
    assert!(visual.debug_bounds("context-entry-rule-project").is_some());
    assert!(visual.debug_bounds("context-entry-skill-0").is_some());

    visual.simulate_click(sys_rules_point, Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert!(selected.is_none());
    assert!(!expanded.contains("system"));
    assert!(!expanded.contains("rules"));
    assert!(!expanded.contains("skills"));
    assert!(visual.debug_bounds("context-content-system").is_none());

    let mcp_point = garden_cell_point(cx, &window, "mcp");
    visual.simulate_click(mcp_point, Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("mcp"));
    assert!(expanded.contains("mcp-0"));
    assert!(expanded.contains("mcp-1"));
    assert!(visual.debug_bounds("context-entry-mcp-0-tool-0").is_some());
    assert!(visual.debug_bounds("context-entry-mcp-1-tool-0").is_some());

    let free_point = garden_cell_point(cx, &window, "free");
    visual.simulate_click(free_point, Default::default());
    visual.run_until_parked();
    let (selected, _, _, _, _, _) = panel_snapshot(cx, &window);
    assert!(selected.is_none(), "free stone clears selection");

    let mcp_row = visual.debug_bounds("context-entry-mcp-1").unwrap();
    visual.simulate_click(mcp_row.center(), Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("mcp"));
    assert!(
        !expanded.contains("mcp-1"),
        "the stone click left the row open, so a row click toggles it closed"
    );
    visual.simulate_click(mcp_row.center(), Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("mcp"));
    assert!(expanded.contains("mcp-1"));

    let mcp_row_zero = visual.debug_bounds("context-entry-mcp-0").unwrap();
    visual.simulate_mouse_move(mcp_row_zero.center(), None, Default::default());
    visual.run_until_parked();
    let (selected, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("mcp"));
    assert_eq!(hovered.as_deref(), Some("mcp"));
    assert!(hover_local.is_none());
    visual.simulate_click(mcp_row_zero.center(), Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("mcp"));
    assert!(!expanded.contains("mcp-0"));
    assert!(expanded.contains("mcp-1"));
    let mcp_row_one = visual.debug_bounds("context-entry-mcp-1").unwrap();
    visual.simulate_click(mcp_row_one.center(), Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert!(
        selected.is_none(),
        "collapsing the last expanded row clears selected_stone"
    );
    assert!(!expanded.contains("mcp-1"));
    visual.simulate_mouse_move(point(px(2.0), px(2.0)), None, Default::default());
    visual.run_until_parked();
    let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
    assert!(hovered.is_none());
    assert!(hover_local.is_none());
}

#[gpui::test]
fn reveal_waits_for_real_targets_and_never_selects_missing_stones(cx: &mut TestAppContext) {
    use holt_proto::ChatContextEntryKind as Kind;
    let _locale = crate::i18n::tests::locale_lock();
    let dialogue_only = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        entries: vec![ctx_entry(
            "message-0",
            Kind::UserMessage,
            None,
            100,
            "hi",
            Vec::new(),
        )],
        ..Default::default()
    };
    let mounted = mount_report(
        cx,
        Some(usage_for(
            dialogue_only,
            Occupancy {
                tokens: 100,
                window: Some(1000),
                estimated: false,
            },
        )),
        520.0,
        700.0,
    );
    let state = mounted.state;
    let window = mounted.window;
    let mut visual = mounted.visual;
    cx.run_until_parked();

    window
        .update(cx, |host, _, cx| {
            host.panel
                .update(cx, |panel, cx| panel.reveal_section("conversation", cx))
        })
        .unwrap();
    visual.run_until_parked();
    let (selected, _, _, expanded, pending, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("dialogue"));
    assert!(expanded.contains("dialogue"));
    assert!(pending.is_none());

    window
        .update(cx, |host, _, cx| {
            host.panel
                .update(cx, |panel, cx| panel.reveal_section("mcp-0", cx))
        })
        .unwrap();
    visual.run_until_parked();
    let (selected, _, _, expanded, pending, _) = panel_snapshot(cx, &window);
    assert_ne!(selected.as_deref(), Some("mcp"));
    assert!(expanded.contains("mcp-0"));
    assert_eq!(pending.as_deref(), Some("mcp-0"));

    let with_mcp = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        loading_mcp_servers: vec!["figma".into(), "linear".into()],
        entries: vec![
            ctx_entry("message-0", Kind::UserMessage, None, 100, "hi", Vec::new()),
            ctx_entry("mcp-0", Kind::McpServer, Some("figma"), 400, "", Vec::new()),
        ],
        ..Default::default()
    };
    state.update(cx, |state, cx| {
        state.chat_usage = Some(usage_for(
            with_mcp,
            Occupancy {
                tokens: 500,
                window: Some(1000),
                estimated: false,
            },
        ));
        cx.notify();
    });
    visual.run_until_parked();
    let (selected, _, _, expanded, pending, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("mcp"));
    assert!(expanded.contains("mcp-0"));
    assert!(pending.is_none());
    assert!(visual.debug_bounds("context-usage-mcp-loading").is_some());

    // No session rows at all: the conversation reveal stays queued and
    // never selects a nonexistent shell stone.
    let setup_only = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        entries: vec![ctx_entry(
            "system",
            Kind::SystemPrompt,
            None,
            300,
            "system",
            Vec::new(),
        )],
        ..Default::default()
    };
    let mounted = mount_report(
        cx,
        Some(usage_for(
            setup_only,
            Occupancy {
                tokens: 300,
                window: Some(1000),
                estimated: false,
            },
        )),
        520.0,
        700.0,
    );
    let window2 = mounted.window;
    let visual2 = mounted.visual;
    cx.run_until_parked();
    window2
        .update(cx, |host, _, cx| {
            host.panel
                .update(cx, |panel, cx| panel.reveal_section("conversation", cx))
        })
        .unwrap();
    visual2.run_until_parked();
    let (selected, _, _, _, pending, _) = panel_snapshot(cx, &window2);
    assert!(selected.is_none());
    assert_eq!(pending.as_deref(), Some("conversation"));
    let _ = visual;
}

#[gpui::test]
fn snapshot_changes_prune_stale_state_and_chat_switches_reset_it(cx: &mut TestAppContext) {
    use holt_proto::ChatContextEntryKind as Kind;
    let _locale = crate::i18n::tests::locale_lock();
    let mounted = mount_report(
        cx,
        Some(usage_for(
            rich_snapshot(),
            Occupancy {
                tokens: 5000,
                window: Some(1_000_000),
                estimated: false,
            },
        )),
        520.0,
        700.0,
    );
    let state = mounted.state;
    let window = mounted.window;
    let mut visual = mounted.visual;
    cx.run_until_parked();
    let tools_point = garden_cell_point(cx, &window, "tools");
    visual.simulate_click(tools_point, Default::default());
    visual.run_until_parked();
    let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("tools"));
    assert!(expanded.contains("tools"));
    window
        .update(cx, |host, _, cx| {
            host.panel.update(cx, |panel, _| {
                panel.hovered_stone = Some("tools".into());
                panel.hover_local = Some((10.0, 10.0));
                panel.expanded.insert("orphan".into());
                panel.pending_scroll = Some("tools".into());
                panel.scroll.set_offset(point(px(0.0), px(-40.0)));
            });
        })
        .unwrap();
    let stripped = holt_proto::ChatContextSnapshot {
        model: "gpt-test".into(),
        entries: vec![ctx_entry(
            "message-0",
            Kind::UserMessage,
            None,
            100,
            "hi",
            Vec::new(),
        )],
        ..Default::default()
    };
    state.update(cx, |state, cx| {
        state.chat_usage = Some(usage_for(
            stripped,
            Occupancy {
                tokens: 100,
                window: Some(1000),
                estimated: false,
            },
        ));
        cx.notify();
    });
    visual.run_until_parked();
    let (selected, hovered, hover_local, expanded, _, pending_scroll) = panel_snapshot(cx, &window);
    assert!(selected.is_none());
    assert!(hovered.is_none());
    assert!(hover_local.is_none());
    assert!(!expanded.contains("tools"));
    assert!(!expanded.contains("orphan"));
    assert!(pending_scroll.is_none());

    window
        .update(cx, |host, _, cx| {
            host.panel.update(cx, |panel, cx| {
                panel.selected_stone = Some("dialogue".into());
                panel.hovered_stone = Some("dialogue".into());
                panel.hover_local = Some((5.0, 5.0));
                panel.expanded.insert("dialogue".into());
                panel.pending_reveal = Some("mcp-0".into());
                panel.pending_scroll = Some("dialogue".into());
                panel.scroll.set_offset(point(px(0.0), px(-60.0)));
                panel.reveal_section("conversation", cx);
            })
        })
        .unwrap();
    state.update(cx, |state, cx| {
        state.selected_chat = Some("other-chat".into());
        cx.notify();
    });
    visual.run_until_parked();
    let (selected, hovered, hover_local, expanded, pending, pending_scroll) =
        panel_snapshot(cx, &window);
    assert!(selected.is_none());
    assert!(hovered.is_none());
    assert!(hover_local.is_none());
    assert!(expanded.is_empty());
    assert!(pending.is_none());
    assert!(pending_scroll.is_none());
    let (cache_snapshot, offset) = cx.read(|cx| {
        let panel = window.read(cx).unwrap().panel.read(cx);
        (
            panel
                .report_cache
                .as_ref()
                .map(|cache| cache.snapshot.clone()),
            panel.scroll.offset(),
        )
    });
    assert!(cache_snapshot.is_some());
    assert_eq!(offset, point(px(0.0), px(0.0)));
}

#[gpui::test]
fn preparing_empty_and_boundary_panels_keep_a_coherent_frame(cx: &mut TestAppContext) {
    use holt_proto::ChatContextEntryKind as Kind;
    let _locale = crate::i18n::tests::locale_lock();
    let empty_usage = usage_for(
        holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            loading_mcp_servers: vec![
                "figma-design-server".into(),
                "linear-work-issues".into(),
                "very-long-mcp-server-name-that-must-truncate".into(),
            ],
            preview: true,
            entries: vec![ctx_entry(
                "system",
                Kind::SystemPrompt,
                None,
                0,
                "system with zero estimated tokens",
                Vec::new(),
            )],
            ..Default::default()
        },
        Occupancy {
            tokens: 0,
            window: None,
            estimated: true,
        },
    );
    let mounted = mount_report(cx, None, 300.0, 420.0);
    let state = mounted.state;
    let window = mounted.window;
    let mut visual = mounted.visual;
    cx.run_until_parked();
    assert!(visual.debug_bounds("context-usage-empty").is_some());
    assert!(visual.debug_bounds("context-usage-preparing").is_some());
    assert!(visual.debug_bounds("context-usage-garden").is_none());

    state.update(cx, |state, cx| {
        state.chat_usage = Some(empty_usage);
        cx.notify();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("context-usage-summary").is_some());
    assert!(visual.debug_bounds("context-usage-mcp-loading").is_some());
    assert!(visual.debug_bounds("context-usage-garden").is_some());
    assert!(visual.debug_bounds("context-usage-garden-empty").is_some());
    assert!(visual.debug_bounds("context-usage-empty").is_none());

    for (width, height) in [(260.0, 360.0), (900.0, 300.0)] {
        visual.simulate_resize(gpui::size(px(width), px(height)));
        visual.run_until_parked();
        assert!(visual.debug_bounds("context-usage-mcp-loading").is_some());
        assert!(visual.debug_bounds("context-usage-scroll").is_some());
        assert!(visual.debug_bounds("context-usage-garden").is_some());
    }
    let _ = window;
}

#[test]
fn polish_aggregates_mcp_ranks_glyphs_plurals_and_unreported_gap() {
    let _locale = crate::i18n::tests::locale_lock();
    let palette = KansoPalette::from_theme(&Theme::dark());
    let report = ContextUsagePanel::build_report(
        &rich_snapshot(),
        &Occupancy {
            tokens: 5_000,
            window: Some(200_000),
            estimated: false,
        },
        &palette,
    );
    let mcp = report.stone_by_id("mcp").expect("mcp stone");
    assert_eq!(mcp.title, "MCP · 2 servers");
    assert_eq!(mcp.hint, "1/2 loaded");
    let sys_rules = report.stone_by_id("sys_rules").expect("sys_rules stone");
    assert_eq!(sys_rules.hint, "System prompt · 1 rule · 1 skill");
    let tools = report.stone_by_id("tools").expect("tools stone");
    assert_eq!(tools.short, "Tools");

    // Strictly order-preserving weights and top-3 glyphs only.
    let mut active: Vec<&GardenStone> = report.stones.iter().filter(|s| !s.is_free).collect();
    active.sort_by_key(|a| std::cmp::Reverse(a.tokens));
    for pair in active.windows(2) {
        if pair[0].tokens > pair[1].tokens {
            assert!(pair[0].visual_weight > pair[1].visual_weight);
        }
    }
    assert_eq!(active[0].glyph, StoneGlyph::Solid);
    assert_eq!(active[1].glyph, StoneGlyph::Half);
    assert_eq!(active[2].glyph, StoneGlyph::Hollow);
    for rest in &active[3..] {
        assert_eq!(rest.glyph, StoneGlyph::None);
    }

    // Singular counts in en-US.
    let find_sub = |id: &str| {
        report
            .row_by_id(id)
            .and_then(|r| r.sub.as_deref())
            .unwrap_or("")
    };
    assert_eq!(find_sub("shell"), "1 output");
    assert_eq!(find_sub("files"), "1 result");
    assert_eq!(find_sub("dialogue"), "1 turn");
    assert_eq!(find_sub("rules"), "1 file");
    assert_eq!(find_sub("skills"), "1 skill");
    assert_eq!(find_sub("tools"), "2 tools");

    // Unreported gap threshold and tiny non-zero summary percentage.
    assert_eq!(unreported_gap(20_600, 20_600), None);
    assert_eq!(unreported_gap(21_600, 20_600), Some(1_000));
    assert_eq!(unreported_gap(81_000, 20_600), Some(60_400));
    let (tiny_pct, _, _) = summary_occupancy_parts(
        &Occupancy {
            tokens: 400,
            window: Some(1_000_000),
            estimated: false,
        },
        None,
    );
    assert_eq!(tiny_pct.as_deref(), Some("<0.1%"));

    // Default Holt card swatch differentiates tools from conversation.
    let holt = Theme::dark_with_accent(AccentColor::Holt);
    let tools_share = ContextCategoryShare {
        key: "tools",
        label: "Tools".into(),
        tokens: 100,
        color: category_color("tools", &holt),
    };
    assert_ne!(card_display_color(&tools_share, &holt), holt.accent);
}

#[gpui::test]
fn escape_clears_selected_stone_after_stone_click(cx: &mut TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let mounted = mount_report(
        cx,
        Some(usage_for(
            rich_snapshot(),
            Occupancy {
                tokens: 5000,
                window: Some(1_000_000),
                estimated: false,
            },
        )),
        520.0,
        900.0,
    );
    let window = mounted.window;
    let mut visual = mounted.visual;
    cx.run_until_parked();
    let shell_point = garden_cell_point(cx, &window, "shell");
    visual.simulate_click(shell_point, Default::default());
    visual.run_until_parked();
    let (selected, _, _, _, _, _) = panel_snapshot(cx, &window);
    assert_eq!(selected.as_deref(), Some("shell"));
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    let (selected, _, _, _, _, _) = panel_snapshot(cx, &window);
    assert!(selected.is_none(), "escape clears selected_stone");
}
