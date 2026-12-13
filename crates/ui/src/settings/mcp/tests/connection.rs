use super::*;
use gpui::VisualTestContext;
use holt_rpc::mcp::InstallationView;
use std::time::Duration;

const GITHUB: &str = "https://github.com/login/device";
const CONTEXT7: &str = "https://clerk.context7.com/oauth/authorize?state=test&client_id=holt";

fn available(id: &str) -> Value {
    let (category, methods, endpoint, key_url, auth_hosts): (
        &str,
        &[&str],
        &str,
        Option<&str>,
        &[&str],
    ) = match id {
        "github" => (
            "development",
            &["device", "token"],
            "https://api.githubcopilot.com/mcp/",
            Some("https://github.com/settings/personal-access-tokens/new"),
            &[],
        ),
        "context7" => (
            "docs",
            &["oauth", "apiKey"],
            "https://mcp.context7.com/mcp/oauth",
            Some("https://context7.com/dashboard"),
            &["clerk.context7.com"],
        ),
        "deepwiki" => (
            "docs",
            &["direct"],
            "https://mcp.deepwiki.com/mcp",
            None,
            &[],
        ),
        "playwright" => (
            "development",
            &["local"],
            "npx @playwright/mcp@0.0.87",
            None,
            &[],
        ),
        "figma" => (
            "collaboration",
            &["desktop"],
            "http://127.0.0.1:3845/mcp",
            None,
            &[],
        ),
        _ => unreachable!(),
    };
    json!({
        "id": id,
        "displayName": id,
        "category": category,
        "methods": methods,
        "endpoint": endpoint,
        "keyUrl": key_url,
        "authHosts": auth_hosts,
        "nodeMin": (id == "playwright").then_some("20.0"),
        "status": "available"
    })
}

struct Harness<'a> {
    page: Entity<McpPage>,
    engine: Arc<FakeMcpEngine>,
    visual: &'a mut VisualTestContext,
    /// The page's toasts: the shell owns the real stack, the tests record
    /// the page's emissions.
    toasts: Arc<Mutex<Vec<(bool, String)>>>,
    pump: Box<dyn Fn(&mut VisualTestContext)>,
}

impl<'a> Harness<'a> {
    fn new(cx: &'a mut gpui::TestAppContext, presets: Vec<Value>) -> Self {
        cx.update(crate::composer::init);
        let engine = Arc::new(FakeMcpEngine {
            catalog: Mutex::new(Some(presets)),
            ..Default::default()
        });
        let (page, visual, toasts, pump) = mount(cx, &engine);
        visual.simulate_resize(gpui::size(px(640.), px(1000.)));
        pump(visual);
        Self {
            page,
            engine,
            visual,
            toasts,
            pump: Box::new(pump),
        }
    }
    fn pump(&mut self) {
        (self.pump)(self.visual);
    }
    fn click(&mut self, selector: &'static str) {
        management::click(self.visual, selector);
        self.pump();
    }
    fn shown(&mut self, selector: &'static str) -> bool {
        self.visual.debug_bounds(selector).is_some()
    }
    fn send(&mut self, id: &str, event: Value) {
        let streams = self.engine.streams.lock().unwrap();
        let tx = streams.get(id).unwrap_or_else(|| {
            panic!(
                "no stream for {id}; have {:?}",
                streams.keys().collect::<Vec<_>>()
            )
        });
        tx.unbounded_send(event).unwrap();
        drop(streams);
        self.pump();
    }
    fn close(&mut self, id: &str) {
        self.engine.streams.lock().unwrap().remove(id);
        self.pump();
    }
    fn requests(&self) -> Vec<Value> {
        self.engine
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == methods::CONNECT_MCP_PRESET)
            .map(|(_, params)| params.clone())
            .collect()
    }
    fn opened(&self) -> Vec<String> {
        self.page
            .read_with(self.visual, |page, _| page.presets.opened.clone())
    }
    fn saved(&self, id: &str) -> Option<InstallationView> {
        self.page.read_with(self.visual, |page, _| {
            page.presets.installation(id).cloned()
        })
    }
    fn draft(&self, id: &str) -> Option<Entity<ComposerInput>> {
        self.page
            .read_with(self.visual, |page, _| page.presets.key_input(id))
    }
    fn authorize(&mut self, id: &str, url: &str) {
        let code = (id == "github").then_some("ABCD-1234");
        self.send(
            id,
            json!({"stage":"authorizing","url":url,"userCode":code,
            "expiresAt":chrono::Utc::now().timestamp()+300}),
        );
    }
    fn commit(&self, id: &str, method: &str) {
        let mut catalog = self.engine.catalog.lock().unwrap();
        let p = catalog
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["id"] == id)
            .unwrap();
        let enabled = p["installation"]["enabled"].as_bool().unwrap_or(true);
        p["installation"] = json!({"installationId":uuid::Uuid::new_v4(),"method":method,
            "enabled":enabled,"disabledTools":[],"readOnly":null,"toolCount":3});
        p["status"] = json!("installed");
    }
    fn succeed(&mut self, id: &str, method: &str) {
        self.commit(id, method);
        self.send(id, json!({"stage":"succeeded","toolCount":3}));
    }
}

#[gpui::test]
fn connect_buttons_share_a_column_with_or_without_a_menu(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(cx, vec![available("github"), available("deepwiki")]);
    for width in [640., 1100.] {
        h.visual.simulate_resize(gpui::size(px(width), px(900.)));
        h.pump();
        let github = h.visual.debug_bounds("mcp-preset-connect-github").unwrap();
        let wiki = h
            .visual
            .debug_bounds("mcp-preset-connect-deepwiki")
            .unwrap();
        let row = h.visual.debug_bounds("mcp-preset-deepwiki").unwrap();
        assert_eq!(github.right(), wiki.right());
        assert!((wiki.center().y - row.center().y).abs() <= px(1.));
        let add = h.visual.debug_bounds("mcp-open-add").unwrap();
        let title = h.visual.debug_bounds("mcp-title").unwrap();
        assert!(add.left() > title.right());
        assert!((add.center().y - title.center().y).abs() <= px(1.));
    }
}

#[gpui::test]
fn connecting_keeps_the_service_in_catalog_order(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(
        cx,
        vec![
            available("context7"),
            available("deepwiki"),
            available("figma"),
        ],
    );
    let position = |visual: &mut VisualTestContext| {
        let card = visual.debug_bounds("mcp-card-discover-docs").unwrap();
        let summary = visual.debug_bounds("mcp-preset-summary-deepwiki").unwrap();
        assert!(summary.top() > visual.debug_bounds("mcp-preset-context7").unwrap().bottom());
        assert!(summary.bottom() < visual.debug_bounds("mcp-preset-figma").unwrap().top());
        summary.top() - card.top()
    };
    let before = position(h.visual);
    h.click("mcp-preset-connect-deepwiki");
    h.send("deepwiki", json!({"stage":"testing"}));
    h.succeed("deepwiki", "direct");
    assert!(h.shown("mcp-preset-toggle-deepwiki"));
    assert!(!h.shown("mcp-preset-connect-deepwiki"));
    let status = h.visual.debug_bounds("mcp-configured-deepwiki").unwrap();
    let connect = h.visual.debug_bounds("mcp-preset-connect-figma").unwrap();
    assert_eq!(status.center().x, connect.center().x);
    assert_eq!(position(h.visual), before);
    assert_eq!(h.requests().len(), 1);
}

#[gpui::test]
fn browser_sign_in_reuses_one_challenge_and_waits_for_persistence(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(cx, vec![available("github"), available("context7")]);
    assert!(h.opened().is_empty());
    // A double click on Connect starts one attempt, and the dialog with it.
    let pos = h
        .visual
        .debug_bounds("mcp-preset-connect-github")
        .unwrap()
        .center();
    h.visual.simulate_click(pos, Default::default());
    h.visual.simulate_click(pos, Default::default());
    h.pump();
    assert_eq!(
        h.requests(),
        [json!({"presetId":"github","expectedInstallationId":null,"method":"device"})]
    );
    h.send("github", json!({"stage":"checking"}));
    h.authorize("github", GITHUB);
    assert_eq!(h.opened(), [GITHUB]);
    assert_eq!(h.visual.opened_url().as_deref(), Some(GITHUB));
    // The dialog carries the code: copy and reopen ride it.
    assert!(h.shown("mcp-auth-card"));
    h.click("mcp-preset-copy-github");
    assert_eq!(
        h.visual.read_from_clipboard().unwrap().text().as_deref(),
        Some("ABCD-1234")
    );
    h.click("mcp-preset-reopen-github");
    assert_eq!(h.opened(), [GITHUB, GITHUB]);
    assert_eq!(h.requests().len(), 1);

    // The probe stage runs on the button; the dialog stays open.
    h.send("github", json!({"stage":"testing"}));
    assert!(h.shown("mcp-stage-connecting-github"));
    assert!(h.saved("github").is_none());

    // Commit A holds its read. The service still to discover connects on
    // its own; its commit's read must win over the stale one.
    let release = Arc::new(tokio::sync::Notify::new());
    *h.engine.pause.lock().unwrap() = Some(release.clone());
    h.succeed("github", "device");
    assert!(h.shown("mcp-stage-saving-github"));
    assert!(h.saved("github").is_none());
    assert!(h.engine.pause.lock().unwrap().is_none());
    h.click("mcp-preset-connect-context7");
    eprintln!(
        "DBG reqs={:?} streams={:?}",
        h.requests().len(),
        h.engine.streams.lock().unwrap().keys().collect::<Vec<_>>()
    );
    h.authorize("context7", CONTEXT7);
    assert_eq!(h.opened(), [GITHUB, GITHUB, CONTEXT7]);
    assert!(h.shown("mcp-auth-card"));
    assert!(!h.shown("mcp-preset-copy-context7"));
    h.succeed("context7", "oauth");
    assert!(h.shown("mcp-configured-github"));
    assert!(h.shown("mcp-configured-context7"));
    release.notify_one();
    h.pump();
    assert!(h.shown("mcp-configured-github"));
    assert!(h.shown("mcp-configured-context7"));
    for id in ["github", "context7"] {
        assert_eq!(h.saved(id).unwrap().tool_count, Some(3));
    }
    assert_eq!(h.opened().len(), 3);
}

#[gpui::test]
fn switching_cancels_the_browser_and_never_refills_an_old_secret(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(cx, vec![available("github"), available("context7")]);
    h.click("mcp-preset-connect-github");
    h.authorize("github", GITHUB);
    let old = h.engine.streams.lock().unwrap()["github"].clone();
    // The dialog itself carries the switch: choosing the token method
    // drops the browser stream without leaving it.
    h.click("mcp-preset-use-key-github");
    assert!(old.is_closed());
    assert!(!h.shown("mcp-preset-reopen-github"));
    h.visual.simulate_input("draft");
    let draft = h.draft("github").unwrap();
    draft.read_with(h.visual, |input, _| {
        assert!(input.is_masked());
        assert_eq!(input.text(), "draft");
    });
    drop(draft);
    // Escape cancels the whole attempt; the draft goes with the dialog.
    h.visual.simulate_keystrokes("escape");
    h.pump();
    assert!(h.draft("github").is_none());
    // From failure the row keeps both its Retry and its alternatives.
    h.click("mcp-preset-connect-github");
    h.send(
        "github",
        json!({"stage":"failed","code":"githubAppUnavailable"}),
    );
    management::menu_click(h.visual, "preset-github", "use-token");
    h.pump();
    h.draft("github").unwrap().read_with(h.visual, |input, _| {
        assert!(input.is_empty() && input.is_masked())
    });
    h.click("mcp-auth-submit-github");
    assert_eq!(h.requests().len(), 2);
    h.visual.simulate_input("newtoken");
    h.click("mcp-auth-submit-github");
    assert_eq!(
        h.requests()[2],
        json!({"method":"token","secret":"newtoken","presetId":"github","expectedInstallationId":null})
    );
    assert!(h.draft("github").is_none());
    h.succeed("github", "token");
    // The closed menu's exit overlay still dead-hits for a beat.
    management::settle(h.visual);
    h.click("mcp-preset-connect-context7");
    h.authorize("context7", CONTEXT7);
    h.click("mcp-preset-use-key-context7");
    h.visual.simulate_input("newkey");
    h.visual.simulate_keystrokes("enter enter");
    h.pump();
    assert_eq!(h.requests().len(), 5);
    assert_eq!(
        h.requests()[4],
        json!({"method":"apiKey","secret":"newkey","presetId":"context7","expectedInstallationId":null})
    );
    h.succeed("context7", "apiKey");
    assert!(h.draft("context7").is_none());
    assert_eq!(h.opened(), [GITHUB, CONTEXT7]);
}

#[gpui::test]
fn local_guidance_and_direct_connection_are_parameter_free(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(
        cx,
        vec![
            available("playwright"),
            available("figma"),
            available("deepwiki"),
        ],
    );
    h.click("mcp-preset-connect-playwright");
    for code in ["missingRuntime", "nodeTooOld", "missingNpx"] {
        assert!(h.shown("mcp-stage-connecting-playwright"));
        h.send("playwright", json!({"stage":"failed","code":code}));
        assert!(h.shown("mcp-preset-node-download"));
        assert!(h.toasts.lock().unwrap().iter().any(|(ok, _)| !*ok));
        h.click("mcp-preset-retry-playwright");
    }
    h.succeed("playwright", "local");
    h.click("mcp-preset-connect-figma");
    h.send(
        "figma",
        json!({"stage":"failed","code":"desktopUnavailable","reason":"PRIVATE_MARKER"}),
    );
    // The failure reports by toast; the Retry button takes its place.
    assert!(h.shown("mcp-preset-retry-figma"));
    assert!(h.toasts.lock().unwrap().iter().any(|(ok, _)| !*ok));
    assert!(h.saved("figma").is_none());
    h.click("mcp-preset-retry-figma");
    h.succeed("figma", "desktop");
    h.click("mcp-preset-connect-deepwiki");
    h.send("deepwiki", json!({"stage":"testing"}));
    h.succeed("deepwiki", "direct");
    assert!(h.shown("mcp-configured-playwright"));
    assert!(h.shown("mcp-configured-figma"));
    assert!(h.shown("mcp-configured-deepwiki"));
    assert!(h.opened().is_empty());
    for req in h.requests() {
        let method = match req["presetId"].as_str().unwrap() {
            "deepwiki" => "direct",
            "playwright" => "local",
            "figma" => "desktop",
            _ => unreachable!(),
        };
        assert_eq!(
            req,
            json!({"method":method,"presetId":req["presetId"],"expectedInstallationId":null})
        );
    }
}

#[gpui::test]
fn failed_replacement_preserves_the_disabled_account_until_get_confirms_a_change(
    cx: &mut gpui::TestAppContext,
) {
    let mut preset = available("github");
    let old = uuid::Uuid::new_v4();
    preset["status"] = json!("needsAuth");
    preset["installation"] = json!({"installationId":old,"method":"device","enabled":false,"accountLabel":"old","disabledTools":["read"],"readOnly":null});
    let mut h = Harness::new(cx, vec![preset]);
    assert!(h.opened().is_empty());
    assert!(h.shown("mcp-needs-auth-github"));
    h.click("mcp-preset-reconnect-github");
    // The attempt takes over the row's controls; the primary button yields.
    assert!(!h.shown("mcp-preset-reconnect-github"));
    assert_eq!(
        h.requests()[0],
        json!({"method":"device","presetId":"github","expectedInstallationId":old})
    );
    h.send("github", json!({"stage":"failed","code":"authDenied"}));
    let saved = h.saved("github").unwrap();
    assert_eq!(saved.account_label.as_deref(), Some("old"));
    assert!(!saved.enabled);
    assert_eq!(saved.disabled_tools, ["read"]);
    // The row's `···` menu still reaches the key method.
    management::menu_click(h.visual, "preset-github", "key");
    h.pump();
    assert!(h.shown("mcp-auth-card"));
    h.click("mcp-preset-browser-github");
    h.send("github", json!({"stage":"testing"}));
    h.commit("github", "device");
    h.click("mcp-preset-stop-github");
    assert_ne!(h.saved("github").unwrap().installation_id, old);
    assert!(!h.saved("github").unwrap().enabled);
    assert!(h.opened().is_empty());
}

#[gpui::test]
fn a_failed_read_after_commit_retries_get_without_submitting_again(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(cx, vec![available("deepwiki")]);
    h.click("mcp-preset-connect-deepwiki");
    h.send("deepwiki", json!({"stage":"testing"}));
    *h.engine.fail_next.lock().unwrap() = true;
    h.succeed("deepwiki", "direct");
    assert!(h.saved("deepwiki").is_none());
    assert!(!h.shown("mcp-preset-connect-deepwiki"));
    // The failed read surfaces as the page's one reload affordance.
    assert!(h.shown("mcp-reload"));
    h.click("mcp-reload");
    assert!(h.shown("mcp-configured-deepwiki"));
    assert!(!h.shown("mcp-reload"));
    assert_eq!(h.requests().len(), 1);
}

#[gpui::test]
fn empty_stream_interruption_busy_and_late_frames_reconcile_by_get(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(cx, vec![available("deepwiki")]);
    h.click("mcp-preset-connect-deepwiki");
    h.close("deepwiki");
    // The interruption reports by toast; the button becomes Retry.
    assert!(h.shown("mcp-preset-retry-deepwiki"));
    assert!(h.toasts.lock().unwrap().iter().any(|(ok, _)| !*ok));
    h.toasts.lock().unwrap().clear();
    h.click("mcp-preset-retry-deepwiki");
    let late = h.engine.streams.lock().unwrap()["deepwiki"].clone();
    h.send("deepwiki", json!({"stage":"testing"}));
    management::click(h.visual, "mcp-preset-stop-deepwiki");
    let _ = late.unbounded_send(json!({"stage":"succeeded","toolCount":77}));
    h.pump();
    assert!(h.saved("deepwiki").is_none());
    assert!(h.shown("mcp-preset-connect-deepwiki"));
    h.click("mcp-preset-connect-deepwiki");
    h.send("deepwiki", json!({"stage":"failed","code":"busy"}));
    assert!(h.shown("mcp-preset-retry-deepwiki"));
    h.click("mcp-preset-retry-deepwiki");
    h.send("deepwiki", json!({"stage":"testing"}));
    h.commit("deepwiki", "direct");
    h.close("deepwiki");
    assert!(h.shown("mcp-configured-deepwiki"));
    assert_eq!(h.requests().len(), 4);
}

#[gpui::test]
fn only_the_expected_authority_opens_and_the_deadline_retires_the_stream(
    cx: &mut gpui::TestAppContext,
) {
    let mut h = Harness::new(cx, vec![available("context7")]);
    h.click("mcp-preset-connect-context7");
    h.authorize(
        "context7",
        "https://clerk.context7.com.example.org/oauth/authorize?x=1",
    );
    assert!(h.opened().is_empty());
    h.click("mcp-preset-retry-context7");
    h.authorize("context7", CONTEXT7);
    h.visual.executor().advance_clock(Duration::from_secs(301));
    h.pump();
    assert!(h.shown("mcp-preset-retry-context7"));
    assert!(!h.shown("mcp-preset-reopen-context7"));
    assert!(h.engine.streams.lock().unwrap()["context7"].is_closed());
    assert_eq!(h.opened(), [CONTEXT7]);
}

#[gpui::test]
fn leaving_settings_releases_authorization_and_the_secret_draft(cx: &mut gpui::TestAppContext) {
    // An authorization stream in flight closes with the page.
    {
        let mut h = Harness::new(cx, vec![available("github")]);
        h.click("mcp-preset-connect-github");
        h.authorize("github", GITHUB);
        let Harness {
            page,
            engine,
            visual,
            toasts: _,
            pump,
        } = h;
        drop(page);
        visual.update(|window, _| window.remove_window());
        pump(visual);
        assert!(engine.streams.lock().unwrap()["github"].is_closed());
    }
    // A secret draft drops with it.
    cx.update(crate::composer::init);
    let mut h = Harness::new(cx, vec![available("context7")]);
    h.click("mcp-preset-connect-context7");
    h.authorize("context7", CONTEXT7);
    h.click("mcp-preset-use-key-context7");
    h.visual.simulate_input("temporary");
    let input = h.draft("context7").unwrap().downgrade();
    let Harness {
        page,
        engine,
        visual,
        toasts: _,
        pump,
    } = h;
    drop(page);
    visual.update(|window, _| window.remove_window());
    pump(visual);
    assert!(input.upgrade().is_none());
    assert!(engine.streams.lock().unwrap()["context7"].is_closed());
}

#[gpui::test]
fn update_key_uses_existing_identity_and_cancelled_draft_never_reaches_rpc(
    cx: &mut gpui::TestAppContext,
) {
    let old = uuid::Uuid::new_v4();
    let mut item = available("context7");
    item["status"] = json!("needsAuth");
    item["installation"] = json!({"installationId":old,"method":"apiKey","enabled":false,"disabledTools":[],"readOnly":null});
    let mut h = Harness::new(cx, vec![item]);
    // Reconnect opens the dialog's input straight away; Escape discards.
    h.click("mcp-preset-reconnect-context7");
    h.visual.simulate_input("discard");
    h.visual.simulate_keystrokes("escape");
    h.pump();
    assert!(h.draft("context7").is_none());
    assert!(h.requests().is_empty());
    // The row's `···` menu reaches the key method again.
    management::menu_click(h.visual, "preset-context7", "key");
    h.pump();
    h.draft("context7")
        .unwrap()
        .read_with(h.visual, |v, _| assert!(v.is_empty() && v.is_masked()));
    h.visual.simulate_input("replacement");
    h.click("mcp-auth-submit-context7");
    assert_eq!(
        h.requests(),
        [
            json!({"presetId":"context7","expectedInstallationId":old,"method":"apiKey","secret":"replacement"})
        ]
    );
    h.send(
        "context7",
        json!({"stage":"failed","code":"saveFailed","reason":"PRIVATE_MARKER"}),
    );
    assert!(h.draft("context7").is_none());
    assert_eq!(h.saved("context7").unwrap().installation_id, old);
    assert!(!h.saved("context7").unwrap().enabled);
    // Retry re-opens the dialog with an empty masked input; the browser
    // method stays one click away inside it.
    h.click("mcp-preset-retry-context7");
    h.draft("context7")
        .unwrap()
        .read_with(h.visual, |v, _| assert!(v.is_empty() && v.is_masked()));
    h.click("mcp-preset-browser-context7");
    assert!(h.draft("context7").is_none());
    assert_eq!(
        h.requests()[1],
        json!({"presetId":"context7","expectedInstallationId":old,"method":"oauth"})
    );
    assert!(h.opened().is_empty());
}

#[test]
fn trusted_accepts_only_reviewed_oauth_hosts_and_valid_https_queries() {
    use holt_rpc::mcp::PresetMethod;
    let hosts = vec!["mcp.linear.app".to_owned(), "api.supabase.com".to_owned()];
    assert!(presets::trusted(
        "linear",
        PresetMethod::Oauth,
        "https://mcp.linear.app/authorize?client_id=1&state=abc",
        None,
        &hosts
    ));
    assert!(presets::trusted(
        "supabase",
        PresetMethod::Oauth,
        "https://api.supabase.com/v1/oauth/authorize?code_challenge=x",
        None,
        &hosts
    ));
    for untrusted in [
        "https://evil.example/authorize?state=abc",
        "https://mcp.linear.app.evil.example/authorize?state=abc",
        "http://mcp.linear.app/authorize?state=abc",
        "https://mcp.linear.app/authorize",
        "https://mcp.linear.app/authorize?",
        "https://mcp.linear.app/authorize?state=abc#frag",
        "https://user@mcp.linear.app/authorize?state=abc",
        "https://mcp.linear.app:8443/authorize?state=abc",
    ] {
        assert!(
            !presets::trusted("linear", PresetMethod::Oauth, untrusted, None, &hosts),
            "expected rejection for {untrusted}"
        );
    }
    assert!(!presets::trusted(
        "linear",
        PresetMethod::Oauth,
        "https://mcp.linear.app/authorize?state=abc",
        Some("ABCD-1234"),
        &hosts
    ));
}

#[gpui::test]
fn node_too_old_reports_preset_minimum_version(cx: &mut gpui::TestAppContext) {
    let mut chrome = available("playwright");
    chrome["id"] = json!("chrome-devtools");
    chrome["displayName"] = json!("Chrome DevTools");
    chrome["endpoint"] = json!("npx chrome-devtools-mcp@1.16.0");
    chrome["nodeMin"] = json!("20.19");
    let mut h = Harness::new(cx, vec![available("playwright"), chrome]);

    h.click("mcp-preset-connect-playwright");
    h.send("playwright", json!({"stage":"failed","code":"nodeTooOld"}));
    assert!(
        h.toasts
            .lock()
            .unwrap()
            .iter()
            .any(|(ok, msg)| !*ok && msg.contains("20.0")),
        "Playwright NodeTooOld names 20.0"
    );

    h.click("mcp-preset-connect-chrome-devtools");
    h.send(
        "chrome-devtools",
        json!({"stage":"failed","code":"nodeTooOld"}),
    );
    assert!(
        h.toasts
            .lock()
            .unwrap()
            .iter()
            .any(|(ok, msg)| !*ok && msg.contains("20.19")),
        "Chrome DevTools NodeTooOld names 20.19"
    );
}
