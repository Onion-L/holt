use super::*;

const ID: &str = "156d89ca-8a33-423d-90b6-10b94e92bb17";

fn installed(id: &str) -> Value {
    json!({"id":id,"displayName":id,"methods":["direct"],"status":"installed",
        "installation":{"installationId":ID,"enabled":false,"method":"direct","disabledTools":["absent"]}})
}

fn fixture() -> Arc<FakeMcpEngine> {
    Arc::new(FakeMcpEngine {
        catalog: Mutex::new(Some(vec![installed("deepwiki")])),
        ..Default::default()
    })
}

pub(super) fn click(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = visual
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    visual.simulate_click(bounds.center(), Default::default());
    visual.run_until_parked();
}

#[gpui::test]
fn catalog_is_read_only_on_open_and_manual_state_is_independent(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let ids = ["github", "context7", "deepwiki", "playwright", "figma"];
    let discovery =
        ids.map(|id| json!({"id":id,"displayName":id,"methods":[],"status":"available"}));
    *engine.catalog.lock().unwrap() = Some(discovery.to_vec());
    let (page, visual, pump) = mount(cx, &engine);
    assert!(visual.debug_bounds("mcp-preset-github").is_none());
    pump(visual);
    assert!(visual.debug_bounds("mcp-none-installed").is_some());
    let mut bottom = px(0.);
    for selector in [
        "mcp-preset-github",
        "mcp-preset-context7",
        "mcp-preset-deepwiki",
        "mcp-preset-playwright",
        "mcp-preset-figma",
    ] {
        let bounds = visual.debug_bounds(selector).expect(selector);
        assert!(bounds.origin.y >= bottom);
        bottom = bounds.bottom();
    }
    let apply = |visual: &mut gpui::VisualTestContext, value| {
        page.update(visual, |page, cx| {
            page.apply_state(value);
            cx.notify();
        });
        pump(visual);
    };
    let mut all = ids.map(installed);
    all[0]["status"] = json!("needsAuth");
    all[0]["authError"] = json!("authExpired");
    all[0]["installation"]["method"] = json!("device");
    apply(visual, json!({"presets":all}));
    assert!(visual.debug_bounds("mcp-all-installed").is_some());
    assert!(visual.debug_bounds("mcp-preset-error-github").is_some());
    assert!(visual.debug_bounds("mcp-preset-toggle-github").is_some());
    let mut conflict = installed("deepwiki");
    conflict["status"] = json!("nameConflict");
    let manual = json!({"name":"deepwiki","command":"manual","enabled":true});
    let unknown =
        json!({"id":"future","displayName":"Next service","methods":[],"status":"available"});
    apply(
        visual,
        json!({"servers":[manual],"presets":[conflict,unknown]}),
    );
    assert!(visual.debug_bounds("mcp-preset-future").is_some());
    assert!(visual.debug_bounds("mcp-preset-toggle-deepwiki").is_none());
    assert!(visual.debug_bounds("mcp-remove-deepwiki").is_some());
    click(visual, "mcp-preset-existing-deepwiki");
    page.read_with(visual, |page, cx| {
        let editor = page.editor.as_ref().unwrap();
        assert_eq!(editor.command.read(cx).text().to_string(), "manual");
        assert_eq!(page.servers.ready().unwrap().len(), 1);
    });
    page.update(visual, |page, _| page.editor = None);
    apply(
        visual,
        json!({"servers":[manual],"validationError":"bad manual file","presets":[],"presetError":"storeInvalid"}),
    );
    assert!(visual.debug_bounds("mcp-reload").is_some());
    assert!(visual.debug_bounds("mcp-remove-deepwiki").is_some());
    page.read_with(visual, |page, _| {
        assert_eq!(page.validation_error.as_deref(), Some("bad manual file"))
    });
    apply(visual, json!({"servers":[manual]}));
    assert!(visual.debug_bounds("mcp-reload").is_none());
    assert!(visual.debug_bounds("mcp-remove-deepwiki").is_some());
    assert!(visual.debug_bounds("mcp-all-installed").is_none());
    assert_eq!(
        *engine.calls.lock().unwrap(),
        [(methods::GET_MCP_SETTINGS.into(), json!({}))]
    );
}

#[gpui::test]
fn disabled_probe_filters_cancel_and_retry_use_only_the_expected_patch(
    cx: &mut gpui::TestAppContext,
) {
    let engine = fixture();
    let (page, visual, pump) = mount(cx, &engine);
    pump(visual);
    let act = |visual: &mut gpui::VisualTestContext, id| {
        click(visual, id);
        pump(visual);
    };
    let target = json!({"presetId":"deepwiki","expectedInstallationId":ID});
    let last = || engine.calls.lock().unwrap().last().unwrap().clone();
    let saved = |visual: &mut gpui::VisualTestContext| {
        page.read_with(visual, |page, _| {
            page.presets.installation("deepwiki").unwrap().clone()
        })
    };
    act(visual, "mcp-preset-more-deepwiki");
    act(visual, "mcp-preset-test-deepwiki");
    assert_eq!(last(), (methods::TEST_MCP_SERVER.into(), target.clone()));
    assert!(!saved(visual).enabled);
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_some());
    *engine.fail_next.lock().unwrap() = true;
    act(visual, "mcp-preset-test-deepwiki");
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_none());
    assert!(visual.debug_bounds("mcp-preset-error-deepwiki").is_some());
    act(visual, "mcp-preset-manage-deepwiki");
    assert_eq!(last(), (methods::TEST_MCP_SERVER.into(), target));
    act(visual, "mcp-tool-deepwiki-list");
    assert!(visual.debug_bounds("mcp-count-deepwiki-1-2").is_some());
    act(visual, "mcp-preset-cancel-deepwiki");
    assert_eq!(engine.calls.lock().unwrap().len(), 4);
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_some());
    act(visual, "mcp-preset-manage-deepwiki");
    act(visual, "mcp-preset-none-deepwiki");
    assert!(visual.debug_bounds("mcp-count-deepwiki-0-2").is_some());
    *engine.fail_next.lock().unwrap() = true;
    act(visual, "mcp-preset-save-deepwiki");
    assert_eq!(saved(visual).disabled_tools, ["absent"]);
    assert!(visual.debug_bounds("mcp-preset-error-deepwiki").is_some());
    act(visual, "mcp-preset-save-deepwiki");
    assert_eq!(
        last(),
        (
            methods::UPDATE_MCP_PRESET.into(),
            json!({"presetId":"deepwiki","expectedInstallationId":ID,"disabledTools":["absent","list","read"]})
        )
    );
    assert!(!saved(visual).enabled);
    act(visual, "mcp-preset-manage-deepwiki");
    assert!(visual.debug_bounds("mcp-count-deepwiki-0-2").is_some());
    act(visual, "mcp-tool-deepwiki-list");
    act(visual, "mcp-preset-save-deepwiki");
    assert_eq!(saved(visual).disabled_tools, ["absent", "read"]);
    act(visual, "mcp-preset-toggle-deepwiki");
    assert_eq!(
        last(),
        (
            methods::UPDATE_MCP_PRESET.into(),
            json!({"presetId":"deepwiki","expectedInstallationId":ID,"enabled":true})
        )
    );
    assert!(saved(visual).enabled);
}

#[gpui::test]
fn preset_remove_decline_retry_and_return_to_discovery(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let (page, visual, pump) = mount(cx, &engine);
    pump(visual);
    click(visual, "mcp-preset-more-deepwiki");
    click(visual, "mcp-preset-remove-deepwiki");
    click(visual, "mcp-remove-cancel");
    click(visual, "mcp-preset-remove-deepwiki");
    visual.simulate_keystrokes("tab");
    visual.update(|window, cx| {
        assert!(
            page.read(cx)
                .confirm_remove
                .as_ref()
                .unwrap()
                .confirm
                .is_focused(window)
        )
    });
    visual.simulate_keystrokes("escape");
    pump(visual);
    assert_eq!(engine.calls.lock().unwrap().len(), 1);
    *engine.fail_next.lock().unwrap() = true;
    for fail in [true, false] {
        click(visual, "mcp-preset-remove-deepwiki");
        click(visual, "mcp-remove-confirm");
        pump(visual);
        assert_eq!(
            engine.calls.lock().unwrap().last().unwrap(),
            &(
                methods::REMOVE_MCP_SERVER.into(),
                json!({"presetId":"deepwiki","expectedInstallationId":ID})
            )
        );
        assert_eq!(
            visual.debug_bounds("mcp-preset-error-deepwiki").is_some(),
            fail
        );
        assert_eq!(
            visual.debug_bounds("mcp-preset-more-deepwiki").is_some(),
            fail
        );
        assert!(visual.debug_bounds("mcp-preset-deepwiki").is_some());
    }
    assert!(visual.debug_bounds("mcp-none-installed").is_some());
}

#[gpui::test]
fn late_probe_cannot_populate_a_reinstalled_row(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let (page, visual, pump) = mount(cx, &engine);
    pump(visual);
    let release = Arc::new(tokio::sync::Notify::new());
    *engine.pause.lock().unwrap() = Some(release.clone());
    click(visual, "mcp-preset-more-deepwiki");
    click(visual, "mcp-preset-manage-deepwiki");
    pump(visual);
    assert!(visual.debug_bounds("mcp-preset-cancel-deepwiki").is_some());
    let mut next = engine.snapshot();
    next["presets"][0]["installation"]["installationId"] = json!(uuid::Uuid::new_v4());
    page.update(visual, |page, cx| {
        page.apply_state(next);
        cx.notify();
    });
    release.notify_one();
    pump(visual);
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_none());
    assert!(visual.debug_bounds("mcp-tool-deepwiki-read").is_none());
    assert!(visual.debug_bounds("mcp-preset-toggle-deepwiki").is_some());
}

#[gpui::test]
fn cancelling_a_probe_leaves_the_other_row_interactive(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let mut other = installed("github");
    other["installation"]["installationId"] = json!(uuid::Uuid::new_v4());
    other["installation"]["method"] = json!("token");
    engine.catalog.lock().unwrap().as_mut().unwrap().push(other);
    let (page, visual, pump) = mount(cx, &engine);
    pump(visual);
    let release = Arc::new(tokio::sync::Notify::new());
    *engine.pause.lock().unwrap() = Some(release.clone());
    click(visual, "mcp-preset-more-deepwiki");
    click(visual, "mcp-preset-test-deepwiki");
    pump(visual);
    assert!(visual.debug_bounds("mcp-preset-toggle-deepwiki").is_none());
    click(visual, "mcp-preset-toggle-github");
    pump(visual);
    page.read_with(visual, |page, _| {
        assert!(page.presets.installation("github").unwrap().enabled)
    });
    click(visual, "mcp-preset-cancel-deepwiki");
    release.notify_one();
    pump(visual);
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_none());
    assert!(visual.debug_bounds("mcp-preset-error-deepwiki").is_none());
    assert!(visual.debug_bounds("mcp-preset-test-deepwiki").is_some());
}
