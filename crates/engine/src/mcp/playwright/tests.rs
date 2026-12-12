use super::*;

#[test]
fn only_initial_install_has_a_longer_startup_budget() {
    assert_eq!(startup_budget(true), Duration::from_secs(120));
    assert_eq!(startup_budget(false), Duration::from_secs(10));
}

#[test]
fn launch_errors_have_fixed_guidance_and_navigation_errors_are_distinct() {
    for error in [
        "browserType.launchPersistentContext: PRIVATE",
        "Executable doesn't exist at PRIVATE",
        "Browser is not installed. PRIVATE",
    ] {
        assert!(browser_launch_failed(error));
    }
    assert!(!browser_launch_failed("net::ERR_NAME_NOT_RESOLVED"));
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
        let Target::Local { command, args } = presets::find("playwright")
            .unwrap()
            .target(PresetMethod::Local)
            .unwrap()
        else {
            unreachable!()
        };
        Launch::prepare(
            command,
            args,
            dir.path().display().to_string(),
            Instant::now() + startup_budget(true),
        )
        .await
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
