use super::*;

#[test]
fn only_initial_install_has_a_longer_startup_budget() {
    assert_eq!(startup_budget(true), Duration::from_secs(120));
    assert_eq!(startup_budget(false), Duration::from_secs(10));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::mcp::presets::{self, Target};
    use holt_rpc::mcp::PresetMethod;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn script(dir: &TempDir, name: &str, body: &str) {
        let path = dir.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    async fn prepare(dir: &TempDir) -> Result<Launch, PresetError> {
        prepare_with(dir, &[], (20, 0), presets::browser_hint("playwright")).await
    }

    async fn prepare_with(
        dir: &TempDir,
        env: &[(&str, &str)],
        node_min: (u8, u8),
        browser_hint: Option<BrowserHint>,
    ) -> Result<Launch, PresetError> {
        let Target::Local { command, args, .. } = presets::find("playwright")
            .unwrap()
            .target(PresetMethod::Local)
            .unwrap()
        else {
            unreachable!()
        };
        let mut launch = Launch::prepare(
            command,
            args,
            env,
            node_min,
            dir.path().display().to_string(),
            Instant::now() + startup_budget(true),
        )
        .await?;
        launch.browser_hint = browser_hint;
        Ok(launch)
    }

    #[tokio::test]
    async fn node_min_checks_both_major_and_minor_versions() {
        let dir = tempfile::tempdir().unwrap();
        script(&dir, "npx", "exit 0");
        let invalid = PresetError::InvalidNodeVersion;
        let old = PresetError::NodeTooOld;
        for min in [(20, 0), (20, 19)] {
            for (version, expected) in [
                ("v19.9.0", Err(old)),
                ("v20.18.0", if min == (20, 19) { Err(old) } else { Ok(()) }),
                ("v20.19.0", Ok(())),
                ("v22.11.0", Ok(())),
                ("v22.12.0", Ok(())),
                ("v21.0.0", Ok(())),
                ("20.19.0", Err(invalid)),
                ("v20.x.0", Err(invalid)),
                ("v20.19", Err(invalid)),
                ("v20.19.0.1", Err(invalid)),
                ("", Err(invalid)),
            ] {
                script(&dir, "node", &format!("printf '%s\\n' '{version}'"));
                let got = prepare_with(&dir, &[], min, None).await.map(|_| ());
                assert_eq!(got, expected, "min={min:?} version={version:?}");
            }
        }
    }

    #[test]
    fn local_env_includes_extra_vars() {
        let env = config::local_env(
            "/usr/bin".into(),
            &[("CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS", "true")],
        );
        assert_eq!(env["PATH"], "/usr/bin");
        assert_eq!(env["CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS"], "true");
    }

    #[tokio::test]
    async fn session_stays_alive_while_live_server_lives_and_stops_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        script(&dir, "node", "echo v20.19.0");
        script(
            &dir,
            "npx",
            r#"
            echo "$$" > "$PATH/pid"
            while IFS= read -r line; do
                id=$(printf '%s' "$line" | /usr/bin/sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                case "$line" in
                    *'"method":"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}' ;;
                    *) continue ;;
                esac
                printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
            done
        "#,
        );
        let launch = prepare_with(
            &dir,
            &[("EXTRA_FLAG", "yes")],
            (20, 19),
            presets::browser_hint("chrome-devtools"),
        )
        .await
        .unwrap();
        let cwd = launch.cwd.path().to_owned();
        let live = launch.connect().await.unwrap();
        let pid: i32 = fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        live.shutdown().await;
        assert!(!cwd.exists());
        timeout(Duration::from_secs(5), async {
            while unsafe { libc::kill(pid, 0) == 0 } {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn both_browser_hints_map_only_matching_failures_in_live_server() {
        for (id, match_msg, expected_fragment) in [
            (
                "playwright",
                "browserType.launchPersistentContext: PRIVATE",
                "browser_install",
            ),
            (
                "chrome-devtools",
                "Could not find Chrome (ver. 131). PRIVATE",
                "Google Chrome",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            script(&dir, "node", "echo v20.19.0");
            script(
                &dir,
                "npx",
                &format!(
                    r#"
                while IFS= read -r line; do
                    id=$(printf '%s' "$line" | /usr/bin/sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                    case "$line" in
                        *'"method":"initialize"'*) result='{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fixture","version":"1"}}}}' ;;
                        *'bad_call'*) result='{{"isError":true,"content":[{{"type":"text","text":"{match_msg}"}}]}}' ;;
                        *'ok_error'*) result='{{"isError":true,"content":[{{"type":"text","text":"net::ERR_NAME_NOT_RESOLVED"}}]}}' ;;
                        *) continue ;;
                    esac
                    printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
                done
            "#
                ),
            );
            let hint = presets::browser_hint(id).unwrap();
            assert_eq!(hint.preset_id, id);
            let live = prepare_with(&dir, &[], (20, 19), Some(hint))
                .await
                .unwrap()
                .connect()
                .await
                .unwrap();
            let repaired = live
                .call_text("bad_call", &serde_json::json!({}))
                .await
                .unwrap_err();
            assert!(repaired.contains(expected_fragment), "{id}: {repaired}");
            assert!(!repaired.contains("PRIVATE"));
            let passthrough = live
                .call_text("ok_error", &serde_json::json!({}))
                .await
                .unwrap_err();
            assert_eq!(passthrough, "net::ERR_NAME_NOT_RESOLVED");
            live.shutdown().await;
        }
    }

    #[tokio::test]
    async fn dependency_failures_do_not_run_npx_and_retry_checks_again() {
        let dir = tempfile::Builder::new()
            .prefix("node with spaces ")
            .tempdir()
            .unwrap();
        script(&dir, "npx", r#"echo started > "$PATH/started"; exit 1"#);
        assert_eq!(prepare(&dir).await.err(), Some(PresetError::MissingRuntime));
        for (body, code) in [
            ("echo v19.9.0", PresetError::NodeTooOld),
            ("echo v20.x.0", PresetError::InvalidNodeVersion),
            ("echo v20.0.0; exit 1", PresetError::NodeExecutionFailed),
        ] {
            script(&dir, "node", body);
            assert_eq!(prepare(&dir).await.err(), Some(code));
        }
        assert!(!dir.path().join("started").exists());
        script(&dir, "node", r#"[ "$1" = --version ] && echo v20.0.0"#);
        let launch = prepare(&dir).await.unwrap();
        let cwd = launch.cwd.path().to_owned();
        assert_eq!(launch.probe().await, Err(PresetError::NpxExecutionFailed));
        assert!(dir.path().join("started").exists());
        assert!(!cwd.exists());
        fs::remove_file(dir.path().join("npx")).unwrap();
        assert_eq!(prepare(&dir).await.err(), Some(PresetError::MissingNpx));
    }

    #[tokio::test]
    async fn timeout_and_drop_reap_the_launcher_and_its_child() {
        for cancel in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            script(&dir, "node", "echo v22.1.0");
            script(
                &dir,
                "npx",
                r#"
                /bin/sleep 180 &
                echo "$$ $!" > "$PATH/pids"
                wait
            "#,
            );
            let launch = prepare(&dir).await.unwrap();
            let cwd = launch.cwd.path().to_owned();
            let task = tokio::spawn(launch.probe());
            let pids = timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(data) = fs::read_to_string(dir.path().join("pids"))
                        && data.ends_with('\n')
                    {
                        break data
                            .split_whitespace()
                            .map(|pid| pid.parse::<i32>().unwrap())
                            .collect::<Vec<_>>();
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(pids.len(), 2);
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(11)).await;
            assert!(!task.is_finished());
            if cancel {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                tokio::time::advance(Duration::from_secs(109)).await;
                assert_eq!(task.await.unwrap(), Err(PresetError::Timeout));
            }
            tokio::time::resume();
            assert!(!cwd.exists());
            timeout(Duration::from_secs(5), async {
                while pids.iter().any(|pid| unsafe { libc::kill(*pid, 0) == 0 }) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn first_navigation_returns_repair_guidance_without_server_details() {
        let dir = tempfile::tempdir().unwrap();
        script(&dir, "node", "echo v20.0.0");
        script(
            &dir,
            "npx",
            r#"
            while IFS= read -r line; do
                id=$(printf '%s' "$line" | /usr/bin/sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                case "$line" in
                    *'"method":"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}' ;;
                    *'browser_navigate'*) result='{"isError":true,"content":[{"type":"text","text":"browserType.launch: PRIVATE"}]}' ;;
                    *) continue ;;
                esac
                printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
            done
        "#,
        );
        let live = prepare(&dir).await.unwrap().connect().await.unwrap();
        let error = live
            .call_text("browser_navigate", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(error.contains("browser_install"), "{error}");
        assert!(!error.contains("PRIVATE"));
        live.shutdown().await;
    }
}
