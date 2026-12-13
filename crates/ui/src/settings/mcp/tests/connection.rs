use super::*;
use gpui::VisualTestContext;
use holt_rpc::mcp::InstallationView;
use std::time::Duration;

const GITHUB: &str = "https://github.com/login/device";
const CONTEXT7: &str = "https://clerk.context7.com/oauth/authorize?state=test&client_id=holt";

fn available(id: &str) -> Value {
    let methods: &[&str] = match id {
        "github" => &["device", "token"],
        "context7" => &["oauth", "apiKey"],
        "deepwiki" => &["direct"],
        "playwright" => &["local"],
        "figma" => &["desktop"],
        _ => unreachable!(),
    };
    json!({"id":id,"displayName":id,"methods":methods,"status":"available"})
}

struct Harness<'a> {
    page: Entity<McpPage>,
    engine: Arc<FakeMcpEngine>,
    visual: &'a mut VisualTestContext,
    pump: Box<dyn Fn(&mut VisualTestContext)>,
}

impl<'a> Harness<'a> {
    fn new(cx: &'a mut gpui::TestAppContext, presets: Vec<Value>) -> Self {
        cx.update(crate::composer::init);
        let engine = Arc::new(FakeMcpEngine {
            catalog: Mutex::new(Some(presets)),
            ..Default::default()
        });
        let (page, visual, pump) = mount(cx, &engine);
        visual.simulate_resize(gpui::size(px(640.), px(1000.)));
        pump(visual);
        Self {
            page,
            engine,
            visual,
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
        self.engine.streams.lock().unwrap()[id]
            .unbounded_send(event)
            .unwrap();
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
            "enabled":enabled,"disabledTools":[],"toolCount":3});
        p["status"] = json!("installed");
    }
    fn succeed(&mut self, id: &str, method: &str) {
        self.commit(id, method);
        self.send(id, json!({"stage":"succeeded","toolCount":3}));
    }
}

#[gpui::test]
fn browser_sign_in_reuses_one_challenge_and_waits_for_persistence(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(cx, vec![available("github"), available("context7")]);
    assert!(h.opened().is_empty());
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
    h.click("mcp-preset-copy-github");
    assert_eq!(
        h.visual.read_from_clipboard().unwrap().text().as_deref(),
        Some("ABCD-1234")
    );
    h.click("mcp-preset-reopen-github");
    assert_eq!(h.opened(), [GITHUB, GITHUB]);
    assert_eq!(h.requests().len(), 1);
    h.click("mcp-preset-connect-context7");
    assert_eq!(
        h.requests()[1],
        json!({"presetId":"context7","expectedInstallationId":null,"method":"oauth"})
    );
    h.authorize("context7", CONTEXT7);
    assert_eq!(h.opened(), [GITHUB, GITHUB, CONTEXT7]);
    assert!(!h.shown("mcp-preset-copy-context7"));
    h.send("github", json!({"stage":"testing"}));
    assert!(h.shown("mcp-stage-testing-github"));
    assert!(h.saved("github").is_none());

    // Hold Get A with a snapshot taken before B commits. Get B must win.
    let release = Arc::new(tokio::sync::Notify::new());
    *h.engine.pause.lock().unwrap() = Some(release.clone());
    h.succeed("github", "device");
    assert!(h.shown("mcp-stage-refreshing-github"));
    assert!(h.saved("github").is_none());
    assert!(h.engine.pause.lock().unwrap().is_none());
    h.send("context7", json!({"stage":"testing"}));
    h.succeed("context7", "oauth");
    assert!(h.shown("mcp-all-installed"));
    release.notify_one();
    h.pump();
    assert!(h.shown("mcp-all-installed"));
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
    h.click("mcp-preset-stop-github");
    assert!(h.draft("github").is_none());
    h.click("mcp-preset-connect-github");
    h.send(
        "github",
        json!({"stage":"failed","code":"githubAppUnavailable"}),
    );
    h.click("mcp-preset-use-key-github");
    h.draft("github").unwrap().read_with(h.visual, |input, _| {
        assert!(input.is_empty() && input.is_masked())
    });
    h.click("mcp-preset-submit-github");
    assert_eq!(h.requests().len(), 2);
    h.visual.simulate_input("newtoken");
    h.click("mcp-preset-submit-github");
    assert_eq!(
        h.requests()[2],
        json!({"method":"token","secret":"newtoken","presetId":"github","expectedInstallationId":null})
    );
    assert!(h.draft("github").is_none());
    h.succeed("github", "token");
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
        assert!(h.shown("mcp-stage-checking-playwright"));
        h.send("playwright", json!({"stage":"failed","code":code}));
        assert!(h.shown("mcp-preset-node-download"));
        h.click("mcp-preset-retry-playwright");
    }
    h.succeed("playwright", "local");
    h.click("mcp-preset-connect-figma");
    h.send(
        "figma",
        json!({"stage":"failed","code":"desktopUnavailable","reason":"PRIVATE_MARKER"}),
    );
    assert!(h.shown("mcp-preset-error-figma"));
    assert!(h.saved("figma").is_none());
    h.click("mcp-preset-retry-figma");
    h.succeed("figma", "desktop");
    h.click("mcp-preset-connect-deepwiki");
    h.send("deepwiki", json!({"stage":"testing"}));
    h.succeed("deepwiki", "direct");
    assert!(h.shown("mcp-all-installed"));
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
    preset["installation"] = json!({"installationId":old,"method":"device","enabled":false,"accountLabel":"old","disabledTools":["read"]});
    let mut h = Harness::new(cx, vec![preset]);
    assert!(h.opened().is_empty());
    assert!(h.shown("mcp-all-installed"));
    h.click("mcp-preset-reconnect-github");
    assert!(!h.shown("mcp-preset-toggle-github"));
    assert_eq!(
        h.requests()[0],
        json!({"method":"device","presetId":"github","expectedInstallationId":old})
    );
    h.send("github", json!({"stage":"failed","code":"authDenied"}));
    let saved = h.saved("github").unwrap();
    assert_eq!(saved.account_label.as_deref(), Some("old"));
    assert!(!saved.enabled);
    assert_eq!(saved.disabled_tools, ["read"]);
    h.click("mcp-preset-more-github");
    assert!(h.shown("mcp-preset-key-github"));
    h.click("mcp-preset-switch-github");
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
    h.click("mcp-preset-reload-deepwiki");
    assert!(h.shown("mcp-all-installed"));
    assert!(!h.shown("mcp-reload"));
    assert_eq!(h.requests().len(), 1);
}

#[gpui::test]
fn empty_stream_interruption_busy_and_late_frames_reconcile_by_get(cx: &mut gpui::TestAppContext) {
    let mut h = Harness::new(cx, vec![available("deepwiki")]);
    h.click("mcp-preset-connect-deepwiki");
    h.close("deepwiki");
    assert!(h.shown("mcp-preset-error-deepwiki"));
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
    assert!(h.shown("mcp-all-installed"));
    assert!(!h.shown("mcp-preset-error-deepwiki"));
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
fn leaving_settings_releases_authorization_and_the_other_rows_secret(
    cx: &mut gpui::TestAppContext,
) {
    let mut h = Harness::new(cx, vec![available("github"), available("context7")]);
    h.click("mcp-preset-connect-github");
    h.authorize("github", GITHUB);
    h.click("mcp-preset-connect-context7");
    h.click("mcp-preset-use-key-context7");
    h.visual.simulate_input("temporary");
    let input = h.draft("context7").unwrap().downgrade();
    let Harness {
        page,
        engine,
        visual,
        pump,
    } = h;
    drop(page);
    visual.update(|window, _| window.remove_window());
    pump(visual);
    assert!(input.upgrade().is_none());
    assert!(engine.streams.lock().unwrap()["github"].is_closed());
}

#[gpui::test]
fn update_key_uses_existing_identity_and_cancelled_draft_never_reaches_rpc(
    cx: &mut gpui::TestAppContext,
) {
    let old = uuid::Uuid::new_v4();
    let mut item = available("context7");
    item["status"] = json!("needsAuth");
    item["installation"] =
        json!({"installationId":old,"method":"apiKey","enabled":false,"disabledTools":[]});
    let mut h = Harness::new(cx, vec![item]);
    h.click("mcp-preset-reconnect-context7");
    h.visual.simulate_input("discard");
    h.visual.simulate_keystrokes("escape");
    h.pump();
    assert!(h.draft("context7").is_none());
    assert!(h.requests().is_empty());
    h.click("mcp-preset-more-context7");
    h.click("mcp-preset-key-context7");
    h.draft("context7")
        .unwrap()
        .read_with(h.visual, |v, _| assert!(v.is_empty() && v.is_masked()));
    h.visual.simulate_input("replacement");
    h.click("mcp-preset-submit-context7");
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
