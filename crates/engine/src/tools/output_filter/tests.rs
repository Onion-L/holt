use super::*;
use filters::{Kind, classify};
use serde_json::json;

fn shell(cmd: &str) -> Option<Kind> {
    classify("bash", &json!({"command":cmd}), &json!(null))
}

fn start(chat: &ChatRuntime, store: &Arc<Store>, mode: Mode) -> Arc<Run> {
    store.settings.save(OutputFilterSettings { mode }).unwrap();
    Run::start(chat, Some(store)).unwrap()
}

#[test]
fn compares_the_same_results_in_both_experiments() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::load(temp.path()).unwrap());
    let chat = ChatRuntime::load(temp.path(), "chat-1", "device");
    assert!(Run::start(&chat, Some(&store)).is_none());
    let shadow = start(&chat, &store, Mode::Shadow);
    let on = start(&chat, &store, Mode::On);
    // A later change cannot affect the mode of either admitted turn.
    store
        .settings
        .save(OutputFilterSettings::default())
        .unwrap();
    let samples = [
        (
            "cargo check",
            "",
            "    Checking package-# v1.0.0\n",
            "warning: 中文\nerror[E001]: broken",
            true,
        ),
        (
            "pnpm install",
            "",
            "Progress: resolved #, reused 0, downloaded 1, added 0\n",
            "WARN deprecated\nDone",
            false,
        ),
        (
            "pytest -v",
            "",
            "lib/test_one.py::test_case_# PASSED [ 50%]\n",
            "=== 40 passed in 0.50s ===",
            false,
        ),
        (
            "npx jest",
            "",
            "[32mPASS[0m src/components/thing#.spec.ts\n",
            "Test Suites: 40 passed, 40 total\nTests: 80 passed, 80 total",
            false,
        ),
        (
            "vitest run",
            "",
            " ✓ src/test#.spec.ts (2 tests) 12ms\n",
            "Test Files  40 passed (40)\nTests  80 passed (80)",
            false,
        ),
        (
            "go test ./...",
            "",
            "ok  \texample.com/app/package#\t0.016s\n",
            "",
            false,
        ),
        (
            "git status",
            "Changes to be committed:\n",
            "\tmodified:   src/thing#.ts\n",
            "\tdeleted:    src/old.ts",
            false,
        ),
        (
            "git log",
            "",
            "commit #\nAuthor: Someone With A Long Name <user@example.org>\nDate:   Mon\n\n    Commit #\n\n",
            "    End of log",
            false,
        ),
        (
            "rg -n hello src",
            "",
            "crates/engine/src/tools/grep.rs:#:hello world\n",
            "crates/engine/src/tools/grep.rs:99:hello again",
            false,
        ),
        (
            "rg --files",
            "",
            "crates/engine/src/tools/test#.rs\n",
            "README.md",
            false,
        ),
        (
            "npx tsc --noEmit",
            "",
            "src/components/app/editor/long.ts(#,1): error TS1234: type mismatch\n",
            "  expected string",
            true,
        ),
        (
            "npm run build",
            "",
            "Waiting for build worker to be ready\n",
            "ERROR: task failed",
            true,
        ),
    ];
    for (cmd, header, row, tail, failed) in samples {
        let kind = shell(cmd).unwrap();
        let mut raw = header.to_owned();
        for i in 1..=40 {
            raw.push_str(&row.replace('#', &i.to_string()));
        }
        raw.push_str(tail);
        if failed {
            raw.push_str("\n\nCommand exited with code 1");
        }
        assert!(shadow.project(&chat, kind, &raw, failed).is_none());
        assert!(!shadow.dir.exists());
        let body = on
            .project(&chat, kind, &raw, failed)
            .unwrap_or_else(|| panic!("{cmd}"));
        assert!(
            body.contains(
                tail.strip_prefix("crates/engine/src/tools/grep.rs:")
                    .unwrap_or(tail)
            ),
            "{cmd}"
        );
        if failed {
            assert!(body.ends_with("Command exited with code 1"));
        }
        if kind == Kind::Go {
            assert!(body.contains("[40 passing packages omitted]"));
        }
        if kind == Kind::Search {
            for n in 1..=40 {
                assert!(body.contains(&format!("  {n}:hello world\n")));
            }
        }
        let log = std::fs::read_dir(&on.dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(std::fs::read_to_string(log).unwrap(), raw);
        delete_chat(temp.path(), "chat-1");
        let stats = store.snapshot();
        let a = &stats.shadow[kind.category()];
        let b = &stats.on[kind.category()];
        assert_eq!(a.output_tokens, b.output_tokens);
        assert_eq!(a.matched, a.calls);
        assert_eq!(b.matched, b.calls);
        assert!(b.output_tokens < b.original_tokens);
        assert!(
            !serde_json::to_string(&stats)
                .unwrap()
                .contains(raw.lines().next().unwrap())
        );
        println!(
            "{cmd}: {} -> {}",
            estimate_text_tokens(&raw),
            estimate_text_tokens(&body)
        );
    }
}

#[test]
fn no_savings_or_no_recovery_means_no_rewrite() {
    let temp = tempfile::tempdir().unwrap();
    let chat = ChatRuntime::load(temp.path(), "chat-1", "device");
    let store = Arc::new(Store::load(temp.path()).unwrap());
    let on = start(&chat, &store, Mode::On);
    let line = "waiting for a response from the server...\n";
    assert!(
        on.project(&chat, Kind::Log, &line.repeat(3), false)
            .is_none()
    );
    assert!(!on.dir.exists());
    std::fs::write(temp.path().join("tool-output"), "blocked").unwrap();
    assert!(
        on.project(&chat, Kind::Log, &line.repeat(40), false)
            .is_none()
    );
    let stats = &store.snapshot().on["logs"];
    assert_eq!(stats.calls, 2);
    assert_eq!(stats.matched, 0);
    assert_eq!(stats.original_tokens, stats.output_tokens);
}

#[test]
fn bypasses_machine_output_compound_commands_truncation_and_uncertain_results() {
    for cmd in [
        "git diff",
        "git status --porcelain",
        "cargo check --message-format json",
        "go test -json",
        "npm install --json",
        "pytest --collect-only",
        "rg -n query | head",
        "ls && pwd",
        "cargo check\ncargo test",
        "cat source.rs",
        "npm run build > output",
        "npx jest --reporters json",
    ] {
        assert_eq!(shell(cmd), None, "{cmd}");
    }
    let grep = |details| classify("grep", &json!({}), &details);
    assert_eq!(
        grep(json!({"output_mode":"content","warnings":0})),
        Some(Kind::Search)
    );
    assert_eq!(
        grep(json!({"output_mode":"files_with_matches","warnings":0})),
        Some(Kind::Paths)
    );
    assert_eq!(grep(json!({"output_mode":"content","warnings":1})), None);
    assert_eq!(
        grep(json!({"output_mode":"content","warnings":0,"truncated":true})),
        None
    );
    assert_eq!(classify("ls", &json!({}), &json!({"truncated":true})), None);
    assert_eq!(
        classify(
            "bash",
            &json!({"command":"make"}),
            &json!({"truncation":{}})
        ),
        None
    );
    let text = "    Checking abc v1.0.0\n".repeat(100);
    for bad in [
        "Command aborted",
        "Command timed out after 10 seconds",
        "[Showing last 1 line]\nCommand exited with code 1",
    ] {
        assert!(Kind::Build.compact(&format!("{text}{bad}"), true).is_none());
    }
    assert!(
        Kind::Jest
            .compact(&"PASS example.test.js\n".repeat(40), false)
            .is_none()
    );
    assert!(
        Kind::Search
            .compact(
                &"example.rs:1:match\nexample.rs-2-context\n".repeat(40),
                false
            )
            .is_none()
    );
}

#[test]
fn failing_runner_output_keeps_pass_shaped_diagnostics() {
    for (kind, header, echoed, footer) in [
        (
            Kind::Go,
            "--- FAIL: TestOutput (0.01s)\n",
            "ok  \texample.com/important\t0.001s\n",
            "FAIL\texample.com/broken\t0.03s\nFAIL",
        ),
        (
            Kind::Jest,
            "  console.log\n",
            "    PASS important.spec.js\n",
            "FAIL broken.spec.js\nTests: 1 failed, 40 passed",
        ),
        (
            Kind::Pytest,
            "=== ERRORS ===\n",
            "test_case.py::example PASSED [ 10%]\n",
            "1 failed, 40 passed in 0.01s",
        ),
        (
            Kind::Vitest,
            "  stderr | broken\n",
            " ✓ important.spec.ts (5 tests) 20ms\n",
            "Tests  1 failed | 40 passed",
        ),
    ] {
        let raw = format!(
            "{header}{}{footer}\n\nCommand exited with code 1",
            echoed.repeat(40)
        );
        assert!(kind.compact(&raw, true).is_none(), "{kind:?}");
    }
}

#[test]
fn only_verified_runner_reports_can_fold() {
    for (kind, rows, summary) in [
        (Kind::Go, "ok  \tmissing-duration\n", ""),
        (
            Kind::Go,
            "ok  \texample.com/pkg\t0.123s\n",
            "--- FAIL: TestUnexpected\nFAIL",
        ),
        (
            Kind::Jest,
            "    PASS src/echoed.test.js\n",
            "Test Suites: 40 passed, 40 total\nTests: 40 passed, 40 total",
        ),
        (
            Kind::Jest,
            "PASS src/actual.test.js\n",
            "Tests: not a report",
        ),
        (
            Kind::Pytest,
            "lib/test_one.py::test_index PASSED [ 50%]\n",
            "expected 40 passed in this string",
        ),
        (
            Kind::Pytest,
            "lib/test_one.py::test_index PASSED [ 50%]\n",
            "=== 2 passed in 0.01s ===",
        ),
        (
            Kind::Vitest,
            " ✓ src/file.test.ts (2 tests) 12ms\n",
            "Tests  passed through stdout",
        ),
    ] {
        let raw = format!("{}{summary}", rows.repeat(40));
        assert!(kind.compact(&raw, false).is_none(), "{kind:?} {summary}");
    }
}
