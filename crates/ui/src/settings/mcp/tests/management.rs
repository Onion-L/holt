use super::*;

const ID: &str = "156d89ca-8a33-423d-90b6-10b94e92bb17";

fn installed(id: &str) -> Value {
    json!({"id":id,"displayName":id,"category":"docs","methods":["direct"],
        "endpoint":format!("https://mcp.{id}.example/mcp"),"keyUrl":null,"authHosts":[],"nodeMin":null,
        "status":"installed",
        "installation":{"installationId":ID,"enabled":false,"method":"direct","disabledTools":["absent"],"readOnly":null}})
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

/// Let a closed menu's exit phase actually finish: the reap checks wall
/// time (the animation's own clock), so the test clock alone can't retire
/// it, and a fresh press on the trigger must read as open, not toggle.
pub(super) fn settle(visual: &mut gpui::VisualTestContext) {
    std::thread::sleep(std::time::Duration::from_millis(140));
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(300));
    visual.run_until_parked();
}

/// One row's menu: open the `···` trigger, then click a menu item.
pub(super) fn menu_click(visual: &mut gpui::VisualTestContext, key: &str, slug: &str) {
    settle(visual);
    click(visual, leak(format!("mcp-more-{key}")));
    click(visual, leak(format!("mcp-menu-{key}-{slug}")));
}

/// A leaked &'static str so `click` keeps its signature.
fn leak(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

/// The menu's logic state: open (not mid-exit).
fn menu_open(page: &Entity<McpPage>, visual: &mut gpui::VisualTestContext) -> bool {
    page.read_with(visual, |page, _| page.presets.menu.is_open())
}

#[gpui::test]
fn catalog_is_read_only_on_open_and_manual_state_is_independent(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let ids = ["github", "context7", "deepwiki", "playwright", "figma"];
    let discovery = ids.map(|id| {
        json!({"id":id,"displayName":id,"category":"development","methods":[],
            "endpoint":"https://example.invalid/mcp","keyUrl":null,"authHosts":[],"nodeMin":null,"status":"available"})
    });
    *engine.catalog.lock().unwrap() = Some(discovery.to_vec());
    let (page, visual, _toasts, pump) = mount(cx, &engine);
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
    assert!(visual.debug_bounds("mcp-needs-auth-github").is_some());
    assert!(visual.debug_bounds("mcp-disabled-deepwiki").is_some());
    assert!(
        visual
            .debug_bounds("mcp-preset-auth-error-github")
            .is_some()
    );
    assert!(visual.debug_bounds("mcp-preset-toggle-github").is_some());
    let mut conflict = installed("deepwiki");
    conflict["status"] = json!("nameConflict");
    let manual = json!({"name":"deepwiki","command":"manual","enabled":true});
    let unknown = json!({"id":"future","displayName":"Next service","category":"docs","methods":[],
        "endpoint":"https://future.example/mcp","keyUrl":null,"authHosts":[],"nodeMin":null,"status":"available"});
    apply(
        visual,
        json!({"servers":[manual],"presets":[conflict,unknown]}),
    );
    assert!(visual.debug_bounds("mcp-preset-future").is_some());
    assert!(visual.debug_bounds("mcp-preset-toggle-deepwiki").is_none());
    assert!(visual.debug_bounds("mcp-conflict-deepwiki").is_some());
    assert!(visual.debug_bounds("mcp-more-manual-deepwiki").is_some());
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
    assert!(visual.debug_bounds("mcp-more-manual-deepwiki").is_some());
    page.read_with(visual, |page, _| {
        assert_eq!(page.validation_error.as_deref(), Some("bad manual file"))
    });
    apply(visual, json!({"servers":[manual]}));
    assert!(visual.debug_bounds("mcp-reload").is_none());
    assert!(visual.debug_bounds("mcp-more-manual-deepwiki").is_some());
    for slug in [
        "development",
        "docs",
        "database",
        "deployment",
        "collaboration",
    ] {
        assert!(
            visual
                .debug_bounds(leak(format!("mcp-card-discover-{slug}")))
                .is_none()
        );
    }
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
    let (page, visual, toasts, pump) = mount(cx, &engine);
    pump(visual);
    let act = |visual: &mut gpui::VisualTestContext, key: &str, slug: &str| {
        menu_click(visual, key, slug);
        pump(visual);
    };
    let target = json!({"presetId":"deepwiki","expectedInstallationId":ID});
    let last = || engine.calls.lock().unwrap().last().unwrap().clone();
    let saved = |visual: &mut gpui::VisualTestContext| {
        page.read_with(visual, |page, _| {
            page.presets.installation("deepwiki").unwrap().clone()
        })
    };
    let dialog = |visual: &mut gpui::VisualTestContext| {
        visual.debug_bounds("mcp-manage-card-deepwiki").is_some()
    };
    act(visual, "preset-deepwiki", "test");
    assert_eq!(last(), (methods::TEST_MCP_SERVER.into(), target.clone()));
    assert!(!saved(visual).enabled);
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_some());

    // A failed probe leaves no line: the toast carries the reason and the
    // slot reverts to the menu trigger.
    *engine.fail_next.lock().unwrap() = true;
    act(visual, "preset-deepwiki", "test");
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_none());
    assert!(visual.debug_bounds("mcp-more-preset-deepwiki").is_some());
    assert!(toasts.lock().unwrap().iter().any(|(ok, _)| !ok));
    assert!(
        toasts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("timed out")
    );

    // Manage opens the dialog and fetches the list into it.
    *engine.fail_next.lock().unwrap() = false;
    act(visual, "preset-deepwiki", "manage");
    assert!(dialog(visual));
    assert_eq!(last(), (methods::TEST_MCP_SERVER.into(), target));
    assert!(visual.debug_bounds("mcp-tool-deepwiki-list").is_some());
    click(visual, "mcp-tool-deepwiki-list");
    assert!(visual.debug_bounds("mcp-count-deepwiki-1-2").is_some());

    // Cancel closes the dialog and drops the draft with it.
    click(visual, "mcp-preset-cancel-deepwiki");
    pump(visual);
    assert!(!dialog(visual));
    assert_eq!(engine.calls.lock().unwrap().len(), 4);

    act(visual, "preset-deepwiki", "manage");
    click(visual, "mcp-preset-none-deepwiki");
    assert!(visual.debug_bounds("mcp-count-deepwiki-0-2").is_some());
    *engine.fail_next.lock().unwrap() = true;
    click(visual, "mcp-preset-save-deepwiki");
    pump(visual);
    assert_eq!(saved(visual).disabled_tools, ["absent"]);
    // A failed save keeps the dialog and its draft open for a retry.
    assert!(dialog(visual));
    *engine.fail_next.lock().unwrap() = false;
    click(visual, "mcp-preset-save-deepwiki");
    pump(visual);
    assert_eq!(
        last(),
        (
            methods::UPDATE_MCP_PRESET.into(),
            json!({"presetId":"deepwiki","expectedInstallationId":ID,"disabledTools":["absent","list","read"]})
        )
    );
    assert!(!saved(visual).enabled);
    assert!(!dialog(visual));

    // Reopening reflects the saved state; one re-enabled tool saves back.
    act(visual, "preset-deepwiki", "manage");
    assert!(visual.debug_bounds("mcp-count-deepwiki-0-2").is_some());
    click(visual, "mcp-tool-deepwiki-list");
    click(visual, "mcp-preset-save-deepwiki");
    pump(visual);
    assert_eq!(saved(visual).disabled_tools, ["absent", "read"]);
    // The closed menu's exit overlay dead-hits the row for a beat.
    settle(visual);
    click(visual, "mcp-preset-toggle-deepwiki");
    pump(visual);
    assert_eq!(
        last(),
        (
            methods::UPDATE_MCP_PRESET.into(),
            json!({"presetId":"deepwiki","expectedInstallationId":ID,"enabled":true})
        )
    );
    assert!(saved(visual).enabled);
    assert!(visual.debug_bounds("mcp-configured-deepwiki").is_some());
    assert!(visual.debug_bounds("mcp-disabled-deepwiki").is_none());
}

#[gpui::test]
fn preset_remove_decline_retry_and_restore_connect(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let (page, visual, toasts, pump) = mount(cx, &engine);
    pump(visual);
    menu_click(visual, "preset-deepwiki", "remove");
    click(visual, "mcp-remove-cancel");
    menu_click(visual, "preset-deepwiki", "remove");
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
        menu_click(visual, "preset-deepwiki", "remove");
        click(visual, "mcp-remove-confirm");
        pump(visual);
        assert_eq!(
            engine.calls.lock().unwrap().last().unwrap(),
            &(
                methods::REMOVE_MCP_SERVER.into(),
                json!({"presetId":"deepwiki","expectedInstallationId":ID})
            )
        );
        // A failed remove toasts and hands the row back; a successful one
        // restores Connect on the same discovery entry.
        assert_eq!(toasts.lock().unwrap().last().is_some(), fail);
        if fail {
            toasts.lock().unwrap().clear();
        }
        assert_eq!(
            visual.debug_bounds("mcp-more-preset-deepwiki").is_some(),
            fail
        );
        assert!(visual.debug_bounds("mcp-preset-summary-deepwiki").is_some());
        assert_eq!(
            visual.debug_bounds("mcp-preset-connect-deepwiki").is_some(),
            !fail
        );
        assert_eq!(visual.debug_bounds("mcp-disabled-deepwiki").is_some(), fail);
    }
    assert!(visual.debug_bounds("mcp-none-installed").is_some());
}

#[gpui::test]
fn late_probe_cannot_populate_a_reinstalled_row(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let (page, visual, _toasts, pump) = mount(cx, &engine);
    pump(visual);
    let release = Arc::new(tokio::sync::Notify::new());
    *engine.pause.lock().unwrap() = Some(release.clone());
    menu_click(visual, "preset-deepwiki", "manage");
    pump(visual);
    // The dialog's own Cancel covers the in-flight fetch.
    assert!(visual.debug_bounds("mcp-manage-cancel-deepwiki").is_some());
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
fn a_slow_probe_leaves_the_other_row_interactive(cx: &mut gpui::TestAppContext) {
    let engine = fixture();
    let mut other = installed("github");
    other["installation"]["installationId"] = json!(uuid::Uuid::new_v4());
    other["installation"]["method"] = json!("token");
    engine.catalog.lock().unwrap().as_mut().unwrap().push(other);
    let (page, visual, toasts, pump) = mount(cx, &engine);
    pump(visual);
    let release = Arc::new(tokio::sync::Notify::new());
    *engine.pause.lock().unwrap() = Some(release.clone());
    menu_click(visual, "preset-deepwiki", "test");
    pump(visual);
    // The probe rides the trigger in place; the toggle yields to it.
    assert!(visual.debug_bounds("mcp-testing-deepwiki").is_some());
    assert!(visual.debug_bounds("mcp-preset-toggle-deepwiki").is_none());
    click(visual, "mcp-preset-toggle-github");
    pump(visual);
    page.read_with(visual, |page, _| {
        assert!(page.presets.installation("github").unwrap().enabled)
    });
    release.notify_one();
    pump(visual);
    // The late probe lands on its own row only: a success toast, the
    // refreshed count, the trigger back in place.
    assert!(visual.debug_bounds("mcp-count-deepwiki-2-2").is_some());
    assert!(toasts.lock().unwrap().iter().any(|(ok, _)| *ok));
    assert!(visual.debug_bounds("mcp-more-preset-deepwiki").is_some());
}

/// A mixed catalog for layout checks: two installations, three services
/// still to discover and one manual server with a long address.
fn card_fixture() -> Arc<FakeMcpEngine> {
    let mut github = installed("github");
    github["category"] = json!("development");
    github["installation"]["installationId"] = json!(uuid::Uuid::new_v4());
    github["installation"]["method"] = json!("token");
    let discover = |id: &str, category: &str| {
        json!({"id":id,"displayName":id,"category":category,"methods":["direct"],
            "endpoint":format!("https://mcp.{id}.example/mcp"),"keyUrl":null,"authHosts":[],"nodeMin":null,"status":"available"})
    };
    Arc::new(FakeMcpEngine {
        catalog: Mutex::new(Some(vec![
            installed("deepwiki"),
            github,
            discover("context7", "docs"),
            discover("playwright", "development"),
            discover("figma", "collaboration"),
        ])),
        servers: Mutex::new(vec![json!({
            "name":"docs","url":"https://docs.example.com/alpha/beta/gamma/mcp","enabled":true
        })]),
        ..Default::default()
    })
}

/// The row's card, having asserted the row sits entirely inside it.
fn inside(
    visual: &mut gpui::VisualTestContext,
    row: &'static str,
    card: &'static str,
) -> gpui::Bounds<gpui::Pixels> {
    let row = visual
        .debug_bounds(row)
        .unwrap_or_else(|| panic!("missing {row}"));
    let card = visual
        .debug_bounds(card)
        .unwrap_or_else(|| panic!("missing {card}"));
    assert!(
        row.left() >= card.left()
            && row.right() <= card.right()
            && row.top() >= card.top()
            && row.bottom() <= card.bottom(),
        "{row:?} sits outside {card:?}"
    );
    card
}

#[gpui::test]
fn installed_servers_and_discovery_each_share_one_card(cx: &mut gpui::TestAppContext) {
    let engine = card_fixture();
    let (_page, visual, _toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);
    let installed = inside(visual, "mcp-preset-deepwiki", "mcp-card-installed");
    inside(visual, "mcp-preset-github", "mcp-card-installed");
    inside(visual, "mcp-more-manual-docs", "mcp-card-installed");
    let dev = inside(
        visual,
        "mcp-disabled-github",
        "mcp-card-discover-development",
    );
    inside(
        visual,
        "mcp-preset-playwright",
        "mcp-card-discover-development",
    );
    let docs = inside(visual, "mcp-disabled-deepwiki", "mcp-card-discover-docs");
    inside(visual, "mcp-preset-context7", "mcp-card-discover-docs");
    let collab = inside(
        visual,
        "mcp-preset-figma",
        "mcp-card-discover-collaboration",
    );
    for card in [dev, docs, collab] {
        assert_eq!(
            (installed.left(), installed.right()),
            (card.left(), card.right())
        );
    }
    assert!(dev.top() >= installed.bottom());
    assert!(docs.top() >= dev.bottom());
    assert!(collab.top() >= docs.bottom());
}

#[gpui::test]
fn rows_in_each_card_are_separated_by_hairlines(cx: &mut gpui::TestAppContext) {
    let engine = card_fixture();
    let (_page, visual, _toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);
    for (card, divider, above, below) in [
        (
            "mcp-card-installed",
            "mcp-card-installed-divider-0",
            "mcp-preset-deepwiki",
            "mcp-preset-github",
        ),
        (
            "mcp-card-installed",
            "mcp-card-installed-divider-1",
            "mcp-preset-github",
            "mcp-more-manual-docs",
        ),
        (
            "mcp-card-discover-development",
            "mcp-card-discover-development-divider-0",
            "mcp-discover-github",
            "mcp-preset-playwright",
        ),
        (
            "mcp-card-discover-docs",
            "mcp-card-discover-docs-divider-0",
            "mcp-discover-deepwiki",
            "mcp-preset-context7",
        ),
    ] {
        let card = visual.debug_bounds(card).unwrap();
        let divider = visual
            .debug_bounds(divider)
            .unwrap_or_else(|| panic!("missing {divider}"));
        let above = visual.debug_bounds(above).unwrap();
        let below = visual.debug_bounds(below).unwrap();
        assert!(
            divider.top() >= above.bottom() && divider.bottom() <= below.top(),
            "{divider:?} does not separate {above:?} and {below:?}"
        );
        // Border to border, less the card's own hairline on each side.
        assert!(divider.left() - card.left() <= px(1.0));
        assert!(card.right() - divider.right() <= px(1.0));
    }
    assert!(
        visual
            .debug_bounds("mcp-card-installed-divider-2")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds("mcp-card-discover-development-divider-1")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds("mcp-card-discover-docs-divider-1")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds("mcp-card-discover-collaboration-divider-0")
            .is_none()
    );
}

/// The `···` menu floats over the card: opening it never moves a row, and
/// Escape or an outside click closes it again.
#[gpui::test]
fn a_row_menu_never_moves_the_list(cx: &mut gpui::TestAppContext) {
    let engine = card_fixture();
    let (page, visual, _toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);
    let github = visual.debug_bounds("mcp-preset-github").unwrap();
    let figma = visual.debug_bounds("mcp-preset-figma").unwrap();
    let deepwiki = visual.debug_bounds("mcp-preset-deepwiki").unwrap();
    click(visual, "mcp-more-preset-deepwiki");
    // The menu mounts over the list; both neighbouring rows stay put.
    assert!(menu_open(&page, visual));
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-deepwiki-test")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-deepwiki-manage")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-deepwiki-remove")
            .is_some()
    );
    assert_eq!(visual.debug_bounds("mcp-preset-github").unwrap(), github);
    assert_eq!(visual.debug_bounds("mcp-preset-figma").unwrap(), figma);
    assert_eq!(
        visual.debug_bounds("mcp-preset-deepwiki").unwrap(),
        deepwiki
    );
    assert!(deepwiki.bottom() <= github.top(), "rows keep their order");
    // The trigger toggles: a second click closes instead of reopening.
    click(visual, "mcp-more-preset-deepwiki");
    assert!(!menu_open(&page, visual));
    // A settled re-open opens again; Escape closes it.
    settle(visual);
    click(visual, "mcp-more-preset-deepwiki");
    assert!(menu_open(&page, visual));
    visual.simulate_keystrokes("escape");
    pump(visual);
    assert!(!menu_open(&page, visual));
    assert_eq!(visual.debug_bounds("mcp-preset-github").unwrap(), github);
    // A click on a different row's trigger switches menus (after the
    // closing menu's exit overlay retires).
    settle(visual);
    click(visual, "mcp-more-preset-github");
    assert!(menu_open(&page, visual));
    page.read_with(visual, |page, _| {
        assert_eq!(
            page.presets.menu.get(),
            Some(&MenuOwner::Preset("github".into()))
        );
    });
    // The discover rows with a single method carry no menu at all.
    assert!(visual.debug_bounds("mcp-more-preset-context7").is_none());
    // An outside click (the row's own body) closes it.
    click(visual, "mcp-preset-figma");
    assert!(!menu_open(&page, visual));
}

/// A discover row carries one description line and never grows one: what
/// the service asks for lives in the authorization dialog while the user's
/// own request is in flight, and connecting never moves the row.
#[gpui::test]
fn a_discovery_row_shows_its_note_only_in_its_dialog(cx: &mut gpui::TestAppContext) {
    cx.update(crate::composer::init);
    let engine = Arc::new(FakeMcpEngine {
        catalog: Mutex::new(Some(vec![json!({
            "id":"github","displayName":"github","category":"development","methods":["device","token"],
            "endpoint":"https://api.githubcopilot.com/mcp/",
            "keyUrl":"https://github.com/settings/personal-access-tokens/new",
            "authHosts":[],"nodeMin":null,"status":"available"
        })])),
        ..Default::default()
    });
    let (page, visual, _toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);
    let send = |visual: &mut gpui::VisualTestContext, event: Value| {
        engine.streams.lock().unwrap()["github"]
            .unbounded_send(event)
            .unwrap();
        pump(visual);
    };
    let row = visual.debug_bounds("mcp-preset-github").unwrap();
    assert!(visual.debug_bounds("mcp-preset-note-github").is_none());
    click(visual, "mcp-preset-connect-github");
    pump(visual);
    // Checking runs on the button; no dialog, no note, no movement.
    assert!(visual.debug_bounds("mcp-stage-connecting-github").is_some());
    assert!(visual.debug_bounds("mcp-auth-card").is_none());
    assert!(visual.debug_bounds("mcp-preset-note-github").is_none());
    assert_eq!(visual.debug_bounds("mcp-preset-github").unwrap(), row);

    // The authorizing stage opens the dialog, the browser, and the note.
    send(
        visual,
        json!({"stage":"authorizing","url":"https://github.com/login/device",
            "userCode":"ABCD-1234","expiresAt":chrono::Utc::now().timestamp()+300}),
    );
    assert!(visual.debug_bounds("mcp-auth-card").is_some());
    let note = visual.debug_bounds("mcp-preset-note-github").unwrap();
    let code = visual.debug_bounds("mcp-preset-copy-github").unwrap();
    assert!(note.top() >= code.bottom(), "{note:?} sits above the code");
    // The secret alternative rides the dialog, one click away.
    assert!(visual.debug_bounds("mcp-preset-use-key-github").is_some());

    // Esc cancels the attempt through the dialog; the refresh reads back.
    let release = Arc::new(tokio::sync::Notify::new());
    *engine.pause.lock().unwrap() = Some(release.clone());
    visual.simulate_keystrokes("escape");
    pump(visual);
    assert!(visual.debug_bounds("mcp-stage-saving-github").is_some());
    assert!(visual.debug_bounds("mcp-preset-note-github").is_none());
    release.notify_one();
    pump(visual);
    assert_eq!(visual.debug_bounds("mcp-preset-github").unwrap(), row);
    assert!(visual.debug_bounds("mcp-preset-connect-github").is_some());
    let _ = &page;
}

#[gpui::test]
fn a_narrow_window_never_scrolls_the_cards_sideways(cx: &mut gpui::TestAppContext) {
    let engine = card_fixture();
    let (page, visual, _toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(640.), px(1400.)));
    pump(visual);
    let max_offset = visual.read(|cx| page.read(cx).scroll.max_offset());
    assert_eq!(max_offset.x, px(0.0), "the page never scrolls sideways");
    // Text truncates or wraps inside its row; nothing widens its card.
    let manual = inside(visual, "mcp-more-manual-docs", "mcp-card-installed");
    let preset = inside(visual, "mcp-more-preset-github", "mcp-card-installed");
    let discover = inside(
        visual,
        "mcp-preset-connect-figma",
        "mcp-card-discover-collaboration",
    );
    let heading = visual.debug_bounds("mcp-discover-heading").unwrap();
    let search = visual.debug_bounds("mcp-discover-search").unwrap();
    assert!(search.left() > heading.right());
    assert!(search.right() <= discover.right());
    assert_eq!(
        (manual.left(), manual.right()),
        (discover.left(), discover.right())
    );
    assert_eq!(
        (preset.left(), preset.right()),
        (discover.left(), discover.right())
    );
    // The column keeps its 24px margins at the window's narrowest width.
    assert_eq!((discover.left(), discover.right()), (px(24.0), px(616.0)));
}

fn full_catalog_fixture() -> Arc<FakeMcpEngine> {
    let entries = [
        ("github", "GitHub", "development"),
        ("playwright", "Playwright", "development"),
        ("grep", "Grep", "development"),
        ("chrome-devtools", "Chrome DevTools", "development"),
        ("postman", "Postman", "development"),
        ("context7", "Context7", "docs"),
        ("deepwiki", "DeepWiki", "docs"),
        ("openai-docs", "OpenAI Docs", "docs"),
        ("microsoft-learn", "Microsoft Learn", "docs"),
        ("aws-knowledge", "AWS Knowledge", "docs"),
        ("hugging-face", "Hugging Face", "docs"),
        ("firecrawl", "Firecrawl", "docs"),
        ("supabase", "Supabase", "database"),
        ("neon", "Neon", "database"),
        ("sentry", "Sentry", "deployment"),
        ("cloudflare", "Cloudflare", "deployment"),
        ("figma", "Figma Desktop", "collaboration"),
        ("linear", "Linear", "collaboration"),
        ("notion", "Notion", "collaboration"),
    ];
    let presets = entries
        .into_iter()
        .map(|(id, name, category)| {
            if id == "deepwiki" {
                installed(id)
            } else {
                json!({
                    "id": id,
                    "displayName": name,
                    "category": category,
                    "methods": ["direct"],
                    "endpoint": format!("https://mcp.{id}.example/mcp"),
                    "keyUrl": null,
                    "authHosts": [],
                    "nodeMin": null,
                    "status": "available"
                })
            }
        })
        .collect();
    Arc::new(FakeMcpEngine {
        catalog: Mutex::new(Some(presets)),
        ..Default::default()
    })
}

#[gpui::test]
fn discovery_groups_nineteen_services_into_five_ordered_categories(cx: &mut gpui::TestAppContext) {
    let engine = full_catalog_fixture();
    let (_page, visual, _toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(2800.)));
    pump(visual);

    let groups = [
        ("development", 5usize, "mcp-preset-postman"),
        ("docs", 7usize, "mcp-preset-firecrawl"),
        ("database", 2usize, "mcp-preset-neon"),
        ("deployment", 2usize, "mcp-preset-cloudflare"),
        ("collaboration", 3usize, "mcp-preset-notion"),
    ];
    let mut top = px(0.0);
    for (slug, count, last_row) in groups {
        let card = inside(visual, last_row, leak(format!("mcp-card-discover-{slug}")));
        assert!(card.top() > top, "{slug} follows previous card");
        top = card.bottom();
        assert!(
            visual
                .debug_bounds(leak(format!(
                    "mcp-card-discover-{slug}-divider-{}",
                    count - 2
                )))
                .is_some(),
            "{slug} has {count} rows"
        );
        assert!(
            visual
                .debug_bounds(leak(format!(
                    "mcp-card-discover-{slug}-divider-{}",
                    count - 1
                )))
                .is_none(),
            "{slug} has no extra divider past {count} rows"
        );
    }
    inside(visual, "mcp-discover-deepwiki", "mcp-card-discover-docs");
}

#[gpui::test]
fn search_filters_discovery_only_handles_escape_and_accepts_tab(cx: &mut gpui::TestAppContext) {
    cx.update(crate::composer::init);
    let engine = full_catalog_fixture();
    let (page, visual, _toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(2800.)));
    pump(visual);

    let installed_card = visual.debug_bounds("mcp-card-installed").unwrap();
    let installed_row = visual.debug_bounds("mcp-preset-deepwiki").unwrap();

    // Typing "sen" filters Discovery down to Sentry inside Deployment only.
    click(visual, "mcp-discover-search");
    visual.simulate_input("sen");
    pump(visual);
    assert!(
        visual
            .debug_bounds("mcp-card-discover-deployment")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("mcp-card-discover-deployment-divider-0")
            .is_none()
    );
    inside(visual, "mcp-preset-sentry", "mcp-card-discover-deployment");
    for hidden in ["development", "docs", "database", "collaboration"] {
        assert!(
            visual
                .debug_bounds(leak(format!("mcp-card-discover-{hidden}")))
                .is_none(),
            "{hidden} hidden for 'sen'"
        );
    }
    assert!(visual.debug_bounds("mcp-no-matches").is_none());
    assert_eq!(
        visual.debug_bounds("mcp-card-installed").unwrap(),
        installed_card
    );
    assert_eq!(
        visual.debug_bounds("mcp-preset-deepwiki").unwrap(),
        installed_row
    );

    // Search also matches service summaries case-insensitively.
    let search = visual.read(|cx| page.read(cx).presets.search.clone());
    search.update(visual, |input, cx| input.set_text("pull REQ", cx));
    pump(visual);
    inside(visual, "mcp-preset-github", "mcp-card-discover-development");
    assert!(
        visual
            .debug_bounds("mcp-card-discover-development-divider-0")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds("mcp-card-discover-deployment")
            .is_none()
    );

    // Unknown queries render the empty-search message while Installed stays put.
    search.update(visual, |input, cx| input.set_text("zzzz-none", cx));
    pump(visual);
    assert!(visual.debug_bounds("mcp-no-matches").is_some());
    for hidden in [
        "development",
        "docs",
        "database",
        "deployment",
        "collaboration",
    ] {
        assert!(
            visual
                .debug_bounds(leak(format!("mcp-card-discover-{hidden}")))
                .is_none()
        );
    }
    assert_eq!(
        visual.debug_bounds("mcp-card-installed").unwrap(),
        installed_card
    );

    // Escape clears a focused search input and restores all five cards.
    visual.update(|window, cx| window.focus(&search.focus_handle(cx), cx));
    pump(visual);
    visual.simulate_keystrokes("escape");
    pump(visual);
    assert_eq!(
        search.read_with(visual, |input, _| input.text().to_owned()),
        ""
    );
    for slug in [
        "development",
        "docs",
        "database",
        "deployment",
        "collaboration",
    ] {
        assert!(
            visual
                .debug_bounds(leak(format!("mcp-card-discover-{slug}")))
                .is_some()
        );
    }
    assert!(visual.debug_bounds("mcp-no-matches").is_none());

    // Tab navigation reaches the search input.
    let page_focus = visual.read(|cx| page.read(cx).focus.clone());
    visual.update(|window, cx| window.focus(&page_focus, cx));
    pump(visual);
    let mut reached = false;
    for _ in 0..12 {
        visual.simulate_keystrokes("tab");
        pump(visual);
        if visual.update(|window, cx| search.focus_handle(cx).is_focused(window)) {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches mcp-discover-search");
}

#[gpui::test]
fn read_only_menu_toggle_updates_tool_count_handles_failures_and_hides_on_non_db(
    cx: &mut gpui::TestAppContext,
) {
    let mut supabase = installed("supabase");
    supabase["category"] = json!("database");
    supabase["methods"] = json!(["oauth", "token"]);
    supabase["installation"]["method"] = json!("oauth");
    supabase["installation"]["enabled"] = json!(true);
    supabase["installation"]["disabledTools"] = json!([]);
    supabase["installation"]["readOnly"] = json!(true);
    supabase["installation"]["toolCount"] = json!(12);

    let mut github = installed("github");
    github["category"] = json!("development");
    github["methods"] = json!(["device", "token"]);
    github["installation"]["installationId"] = json!(uuid::Uuid::new_v4());
    github["installation"]["method"] = json!("token");
    github["installation"]["enabled"] = json!(true);
    github["installation"]["disabledTools"] = json!([]);
    github["installation"]["readOnly"] = Value::Null;

    let engine = Arc::new(FakeMcpEngine {
        catalog: Mutex::new(Some(vec![github, supabase])),
        ..Default::default()
    });
    let (page, visual, toasts, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);

    assert!(visual.debug_bounds("mcp-total-supabase-12").is_some());

    // Non-database services with readOnly == null omit Allow writes.
    settle(visual);
    click(visual, "mcp-more-preset-github");
    assert!(visual.debug_bounds("mcp-menu-preset-github-test").is_some());
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-github-readonly")
            .is_none()
    );
    click(visual, "mcp-more-preset-github");

    // Supabase starts read-only: Allow writes is present and unchecked.
    settle(visual);
    click(visual, "mcp-more-preset-supabase");
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-supabase-readonly")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-supabase-readonly-check")
            .is_none()
    );

    // Toggling shows the in-place testing spinner without changing row height.
    let before_row = visual.debug_bounds("mcp-preset-supabase").unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    *engine.pause.lock().unwrap() = Some(release.clone());
    click(visual, "mcp-menu-preset-supabase-readonly");
    assert!(visual.debug_bounds("mcp-testing-supabase").is_some());
    assert!(visual.debug_bounds("mcp-more-preset-supabase").is_none());
    assert_eq!(
        visual
            .debug_bounds("mcp-preset-supabase")
            .unwrap()
            .size
            .height,
        before_row.size.height
    );

    // Completing updates readOnly, tool_count, and adds the checkmark.
    release.notify_one();
    pump(visual);
    assert!(visual.debug_bounds("mcp-testing-supabase").is_none());
    assert!(visual.debug_bounds("mcp-more-preset-supabase").is_some());
    assert!(visual.debug_bounds("mcp-total-supabase-20").is_some());
    page.read_with(visual, |page, _| {
        assert_eq!(
            page.presets.installation("supabase").unwrap().read_only,
            Some(false)
        );
    });
    assert_eq!(
        engine.calls.lock().unwrap().last().unwrap(),
        &(
            methods::UPDATE_MCP_PRESET.into(),
            json!({
                "presetId": "supabase",
                "expectedInstallationId": ID,
                "readOnly": false,
            })
        )
    );

    settle(visual);
    click(visual, "mcp-more-preset-supabase");
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-supabase-readonly-check")
            .is_some()
    );

    // Failure keeps the previous state, surfaces a toast, and returns the row to idle.
    *engine.fail_next.lock().unwrap() = true;
    click(visual, "mcp-menu-preset-supabase-readonly");
    pump(visual);
    assert!(!toasts.lock().unwrap().is_empty());
    assert!(visual.debug_bounds("mcp-testing-supabase").is_none());
    assert!(visual.debug_bounds("mcp-more-preset-supabase").is_some());
    page.read_with(visual, |page, _| {
        assert_eq!(
            page.presets.installation("supabase").unwrap().read_only,
            Some(false)
        );
    });
    settle(visual);
    click(visual, "mcp-more-preset-supabase");
    assert!(
        visual
            .debug_bounds("mcp-menu-preset-supabase-readonly-check")
            .is_some()
    );
}
