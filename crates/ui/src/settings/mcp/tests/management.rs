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

/// A mixed catalog for layout checks: two installations, three services
/// still to discover and one manual server with a long address.
fn card_fixture() -> Arc<FakeMcpEngine> {
    let mut github = installed("github");
    github["installation"]["installationId"] = json!(uuid::Uuid::new_v4());
    github["installation"]["method"] = json!("token");
    let discover =
        |id: &str| json!({"id":id,"displayName":id,"methods":["direct"],"status":"available"});
    Arc::new(FakeMcpEngine {
        catalog: Mutex::new(Some(vec![
            installed("deepwiki"),
            github,
            discover("context7"),
            discover("playwright"),
            discover("figma"),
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
    let (_page, visual, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);
    let installed = inside(visual, "mcp-preset-deepwiki", "mcp-card-installed");
    inside(visual, "mcp-preset-github", "mcp-card-installed");
    inside(visual, "mcp-remove-docs", "mcp-card-installed");
    let discover = inside(visual, "mcp-preset-context7", "mcp-card-discover");
    inside(visual, "mcp-preset-playwright", "mcp-card-discover");
    inside(visual, "mcp-preset-figma", "mcp-card-discover");
    // One card per group, and the two are flush left and right.
    assert_eq!(
        (installed.left(), installed.right()),
        (discover.left(), discover.right())
    );
    assert!(discover.top() >= installed.bottom());
}

#[gpui::test]
fn rows_in_each_card_are_separated_by_hairlines(cx: &mut gpui::TestAppContext) {
    let engine = card_fixture();
    let (_page, visual, pump) = mount(cx, &engine);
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
            "mcp-remove-docs",
        ),
        (
            "mcp-card-discover",
            "mcp-card-discover-divider-0",
            "mcp-preset-context7",
            "mcp-preset-playwright",
        ),
        (
            "mcp-card-discover",
            "mcp-card-discover-divider-1",
            "mcp-preset-playwright",
            "mcp-preset-figma",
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
    assert!(visual.debug_bounds("mcp-card-discover-divider-2").is_none());
}

/// A joined card keeps a row's expansion to itself: the detail area sits
/// between the row and the hairline that ends it, and the next row follows.
#[gpui::test]
fn an_expanded_row_keeps_its_detail_above_its_divider(cx: &mut gpui::TestAppContext) {
    let engine = card_fixture();
    let (_page, visual, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);
    let next = visual.debug_bounds("mcp-preset-github").unwrap();
    click(visual, "mcp-preset-more-deepwiki");
    pump(visual);
    inside(visual, "mcp-preset-test-deepwiki", "mcp-card-installed");
    let detail = visual.debug_bounds("mcp-preset-test-deepwiki").unwrap();
    let divider = visual.debug_bounds("mcp-card-installed-divider-0").unwrap();
    let moved = visual.debug_bounds("mcp-preset-github").unwrap();
    assert!(
        detail.bottom() <= divider.top(),
        "{divider:?} cuts through the detail"
    );
    assert!(
        divider.bottom() <= moved.top(),
        "{divider:?} cuts through the next row"
    );
    assert!(moved.top() > next.top(), "the next row did not give way");
}

/// A catalog row carries one description line. What the service needs or
/// asks for shows only while the user's own request is in flight: under the
/// code a sign-in waits on — never at rest, never while a refresh runs on
/// its own, never beside the error a failure explains.
#[gpui::test]
fn a_discovery_row_shows_its_note_only_while_its_request_is_in_flight(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(crate::composer::init);
    let engine = Arc::new(FakeMcpEngine {
        catalog: Mutex::new(Some(vec![json!({
            "id":"github","displayName":"github","methods":["device","token"],"status":"available"
        })])),
        ..Default::default()
    });
    let (_page, visual, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(1100.), px(1400.)));
    pump(visual);
    let send = |visual: &mut gpui::VisualTestContext, event: Value| {
        engine.streams.lock().unwrap()["github"]
            .unbounded_send(event)
            .unwrap();
        pump(visual);
    };
    inside(visual, "mcp-preset-summary-github", "mcp-preset-github");
    assert!(visual.debug_bounds("mcp-preset-note-github").is_none());
    let row = visual.debug_bounds("mcp-preset-github").unwrap();
    let summary = visual.debug_bounds("mcp-preset-summary-github").unwrap();
    // Nothing stacks under the description: the row ends one bottom padding
    // (12px) below that line, where one more line would add at least 22px.
    let below = row.bottom() - summary.bottom();
    assert!(
        below <= px(16.0),
        "{below} of row under the description line"
    );
    click(visual, "mcp-preset-connect-github");
    pump(visual);
    assert!(visual.debug_bounds("mcp-stage-checking-github").is_some());
    inside(visual, "mcp-preset-note-github", "mcp-card-discover");
    // Cancelling rereads settings on the row's own; the note is already gone.
    let release = Arc::new(tokio::sync::Notify::new());
    *engine.pause.lock().unwrap() = Some(release.clone());
    click(visual, "mcp-preset-stop-github");
    pump(visual);
    assert!(visual.debug_bounds("mcp-stage-refreshing-github").is_some());
    assert!(visual.debug_bounds("mcp-preset-note-github").is_none());
    release.notify_one();
    pump(visual);
    // Again, through to the browser: the note sits under the code to enter.
    click(visual, "mcp-preset-connect-github");
    pump(visual);
    send(
        visual,
        json!({"stage":"authorizing","url":"https://github.com/login/device",
            "userCode":"ABCD-1234","expiresAt":chrono::Utc::now().timestamp()+300}),
    );
    let code = visual.debug_bounds("mcp-preset-copy-github").unwrap();
    let note = visual.debug_bounds("mcp-preset-note-github").unwrap();
    assert!(
        note.top() >= code.bottom(),
        "{note:?} sits above the code {code:?}"
    );
    send(visual, json!({"stage":"failed","code":"authDenied"}));
    assert!(visual.debug_bounds("mcp-preset-error-github").is_some());
    assert!(visual.debug_bounds("mcp-preset-note-github").is_none());
}

#[gpui::test]
fn a_narrow_window_never_scrolls_the_cards_sideways(cx: &mut gpui::TestAppContext) {
    let engine = card_fixture();
    let (page, visual, pump) = mount(cx, &engine);
    visual.simulate_resize(gpui::size(px(640.), px(1400.)));
    pump(visual);
    let max_offset = visual.read(|cx| page.read(cx).scroll.max_offset());
    assert_eq!(max_offset.x, px(0.0), "the page never scrolls sideways");
    // Text truncates or wraps inside its row; nothing widens its card.
    let manual = inside(visual, "mcp-remove-docs", "mcp-card-installed");
    let preset = inside(visual, "mcp-preset-more-github", "mcp-card-installed");
    let discover = inside(visual, "mcp-preset-connect-figma", "mcp-card-discover");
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
