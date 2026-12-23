const MIN_PASSES: usize = 10;
const EXIT_101: &str = "\n\nCommand exited with code 101";

/// Only a literal invocation. No shell expressions, selectors, harness
/// arguments or custom output formats. Never change what the shell runs.
pub(super) fn eligible(command: &str) -> bool {
    if !command
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" -_".contains(&b))
    {
        return false;
    }
    let mut words = command.split_ascii_whitespace();
    if words.next() != Some("cargo") || words.next() != Some("test") {
        return false;
    }
    while let Some(word) = words.next() {
        match word {
            "--lib" | "--locked" | "--offline" | "--frozen" | "--release" | "--workspace" => {}
            "-p" | "--package" | "--test" => {
                if words.next().is_none_or(|name| name.starts_with('-')) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

struct Report<'a> {
    header: &'a str,
    retained: String,
    rest: &'a str,
    passed: usize,
}

// The local shell delivers stdout, then stderr. Only touch the initial
// libtest list. Failure bodies can contain arbitrary text, even "... ok".
fn parse(text: &str, is_error: bool) -> Option<Report<'_>> {
    if text.len() > crate::tools::DEFAULT_MAX_BYTES
        || text.lines().count() > crate::tools::DEFAULT_MAX_LINES
    {
        return None;
    }
    let (header, body) = text.strip_prefix('\n')?.split_once('\n')?;
    let count: usize = header
        .strip_prefix("running ")?
        .strip_suffix(" tests")?
        .parse()
        .ok()?;
    let (list, rest) = body.split_once("\n\n")?;
    let mut retained = String::new();
    let (mut passed, mut failed, mut ignored) = (0, 0, 0);
    for line in list.lines() {
        let (name, status) = line.strip_prefix("test ")?.split_once(" ... ")?;
        if name.is_empty() || name.contains(char::is_whitespace) {
            return None;
        }
        match status {
            "ok" => {
                passed += 1;
                continue;
            }
            "FAILED" => failed += 1,
            s if s == "ignored" || s.starts_with("ignored, ") => ignored += 1,
            _ => return None,
        }
        retained.push_str(line);
        retained.push('\n');
    }
    if passed < MIN_PASSES || count != passed + failed + ignored || is_error != (failed > 0) {
        return None;
    }
    let mut summaries = rest.lines().filter_map(|l| l.strip_prefix("test result: "));
    let summary = summaries.next()?;
    let status = if is_error { "FAILED" } else { "ok" };
    let expected = format!(
        "{status}. {passed} passed; {failed} failed; {ignored} ignored; 0 measured; 0 filtered out; finished in "
    );
    let seconds = summary
        .strip_prefix(&expected)?
        .strip_suffix('s')?
        .parse::<f64>()
        .ok()?;
    if !seconds.is_finite()
        || seconds < 0.0
        || summaries.next().is_some()
        || rest.lines().any(|l| l.starts_with("running "))
        || text.contains("[Showing lines ")
        || text.contains("[Showing last ")
        || is_error != text.ends_with(EXIT_101)
        || (is_error && !rest.starts_with("failures:\n"))
        || (!is_error && !rest.starts_with("test result: "))
    {
        return None;
    }
    Some(Report {
        header,
        retained,
        rest,
        passed,
    })
}

pub(super) fn compact(text: &str, is_error: bool) -> Option<String> {
    let Report {
        header,
        retained,
        rest,
        passed,
    } = parse(text, is_error)?;
    Some(format!(
        "\n{header}\n[{passed} passing test names omitted]\n{retained}\n{rest}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passing(n: usize) -> String {
        let mut log = format!("\nrunning {n} tests\n");
        for i in 0..n {
            log.push_str(&format!("test checks::test_number_{i} ... ok\n"));
        }
        log.push_str(&format!("\ntest result: ok. {n} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n"));
        log
    }

    #[test]
    fn only_simple_cargo_invocations() {
        for command in [
            "cargo test",
            "cargo test --locked --offline -p holt-core --lib",
            "cargo test --test all",
        ] {
            assert!(eligible(command), "{command}");
        }
        for command in [
            "cargo test foo",
            "cargo nextest run",
            "cargo test -- --nocapture",
            "cargo test -- --list",
            "cargo test --message-format=json",
            "cargo test --test",
            "cargo test -p --lib",
            "cargo test | tail",
            "cargo test; echo hi",
            "cargo test && exit",
            "cargo test\ncargo test",
            "cargo test >log",
        ] {
            assert!(!eligible(command), "{command}");
        }
    }

    #[test]
    fn unrelated_small_ambiguous_or_truncated_output_passes_through() {
        let log = passing(10);
        assert!(parse(&log, true).is_none());
        for sample in [
            passing(0),
            passing(1),
            passing(9),
            log.replace("running 10", "running 11"),
            log.replace("10 passed", "11 passed"),
            log.replace("0 filtered", "1 filtered"),
            log.replace("0.01s", "unknown"),
            log.replace(" ... ok", " ... custom"),
            format!("{log}{log}"),
            format!("{log}[Showing lines 2-42 of 42. Full output: x]"),
            format!("{log}{}", "x".repeat(crate::tools::DEFAULT_MAX_BYTES)),
            format!("{log}{}", "\n".repeat(crate::tools::DEFAULT_MAX_LINES)),
            "error[E0308]: mismatched types".into(),
        ] {
            assert!(parse(&sample, false).is_none(), "unexpected match");
        }
    }

    #[test]
    fn success_keeps_ignored_reasons_and_warnings() {
        let mut log = passing(10)
            .replace("running 10", "running 11")
            .replace("0 ignored", "1 ignored")
            .replace(
                "\n\ntest result:",
                "\ntest optional ... ignored, requires GPU\n\ntest result:",
            );
        log.push_str("warning: 中文 warning\n");
        let compact = compact(&log, false).unwrap();
        assert!(compact.contains("10 passing test names omitted"));
        assert!(!compact.contains("checks::test_number"));
        assert!(compact.contains("test optional ... ignored, requires GPU"));
        assert!(compact.ends_with("warning: 中文 warning\n"));
    }

    #[test]
    fn failures_retain_even_success_lookalikes_and_require_matching_exit() {
        let log = passing(10)
            .replace("running 10","running 11")
            .replace("0 failed","1 failed")
            .replace("\n\ntest result: ok.", "\ntest broken ... FAILED\n\nfailures:\n\n---- broken stdout ----\ntest printed ... ok\n\nfailures:\n    broken\n\ntest result: FAILED.");
        for ending in [
            "",
            "\n\nCommand aborted",
            "\n\nCommand timed out after 1 seconds",
            "\n\nCommand exited with code 1",
        ] {
            assert!(parse(&format!("{log}{ending}"), true).is_none());
        }
        let full = format!("{log}{EXIT_101}");
        let parsed = parse(&full, true).unwrap();
        assert!(parsed.rest.contains("test printed ... ok"));
        assert!(parsed.retained.contains("broken ... FAILED"));
    }
}
