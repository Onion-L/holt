//! View tests: the summary's checkout label and occupancy copy, and the report
//! text as one window selection in reading order.

use std::sync::Arc;

use gpui::TestAppContext;

use super::*;
use crate::chat_usage::tests::common::{ReportHost, report_entry};

#[test]
fn the_summary_names_the_checkout_and_prints_occupancy() {
    let _locale = crate::i18n::tests::locale_lock();
    assert_eq!(
        checkout_label(Some("/work/holt/"), Some("main")),
        "holt · main"
    );
    assert_eq!(checkout_label(Some("/work/holt"), None), "holt");
    assert_eq!(
        checkout_label(None, None),
        t!("conversation_transcript.usage.report.no_repo")
    );

    let measured = Occupancy {
        tokens: 18_164,
        window: Some(272_000),
        estimated: false,
    };
    let (pct, line) = summary_occupancy_line(&measured, Some(0.988));
    assert_eq!(pct.as_deref(), Some("6.7%"));
    assert_eq!(
        line,
        t!(
            "conversation_transcript.usage.report.occupancy_with_cache",
            occupancy = t!(
                "conversation_transcript.usage.report.occupancy_with_window",
                used = "18.2k",
                window = "272k"
            ),
            cache = "98.8%"
        )
    );
    let estimated = Occupancy {
        estimated: true,
        ..measured
    };
    let (est_pct, est_line) = summary_occupancy_line(&estimated, None);
    assert_eq!(est_pct.as_deref(), Some("≈6.7%"));
    assert_eq!(
        est_line,
        t!(
            "conversation_transcript.usage.report.occupancy_with_window",
            used = "≈18.2k",
            window = "272k"
        )
    );
    let unknown = Occupancy {
        window: None,
        ..measured
    };
    let (unk_pct, unk_line) = summary_occupancy_line(&unknown, None);
    assert!(unk_pct.is_none());
    assert_eq!(
        unk_line,
        t!(
            "conversation_transcript.usage.tokens_only",
            tokens = "18.2k"
        )
    );
}

#[gpui::test]
fn report_text_joins_the_window_selection_in_reading_order(cx: &mut TestAppContext) {
    use holt_proto::ChatContextEntryKind as Kind;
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
                    report_entry(
                        "system",
                        Kind::SystemPrompt,
                        "system line one\nsystem line two",
                    ),
                    holt_proto::ChatContextEntry {
                        children: vec![report_entry("tool-0", Kind::Tool, "tool schema")],
                        ..report_entry("tools", Kind::ToolDefinitions, "")
                    },
                ],
            })),
            ..Default::default()
        });
        cx.notify();
    });
    let window = cx.add_window({
        let state = state.clone();
        move |_, cx| ReportHost {
            panel: cx.new(|cx| ContextUsagePanel::new(state, cx)),
        }
    });
    let mut visual = gpui::VisualTestContext::from_window(*window, cx);
    visual.simulate_resize(gpui::size(px(1920.0), px(1600.0)));

    let system_row = visual.debug_bounds("context-entry-system").unwrap();
    visual.simulate_click(system_row.center(), Default::default());
    let system = visual.debug_bounds("context-content-system").unwrap();

    let tools_row = visual.debug_bounds("context-entry-tools").unwrap();
    visual.simulate_click(tools_row.center(), Default::default());
    let tool_row = visual.debug_bounds("context-entry-tool-0").unwrap();
    visual.simulate_click(tool_row.center(), Default::default());
    let tool = visual.debug_bounds("context-content-tool-0").unwrap();

    // From the start of the system prompt's first line to the end of the
    // tool schema's: every run between joins in reading order. A content box
    // pads its text 11px in and 9px down; the first line's middle sits
    // ~18px below the top.
    let start = point(system.left() + px(12.0), system.top() + px(18.0));
    let end = point(tool.right() - px(12.0), tool.top() + px(18.0));
    visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_move(end, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_up(end, gpui::MouseButton::Left, Default::default());
    let selected = |visual: &mut gpui::VisualTestContext| {
        // A run projects the selection onto its text as it paints.
        visual.update(|window, cx| {
            let _ = window.draw(cx);
            gpui::base::TextSelection::selected_text(window, cx)
        })
    };
    assert_eq!(
        selected(&mut visual),
        "system line one\nsystem line two\ntool schema"
    );

    // A press elsewhere in the window clears it.
    visual.simulate_click(point(px(4.0), px(4.0)), Default::default());
    assert_eq!(selected(&mut visual), "");
}
