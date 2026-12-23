//! Allowlisted human-readable formats only. Unknown commands and machine
//! outputs (in particular patches, JSON and porcelain) are never rewritten.
use super::cargo_test;
use serde_json::Value;
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    CargoTest,
    Build,
    GitStatus,
    GitLog,
    Install,
    Pytest,
    Jest,
    Vitest,
    Go,
    Search,
    Paths,
    Diagnostics,
    Log,
}
use Kind::*;

pub(super) fn classify(tool: &str, args: &Value, details: &Value) -> Option<Kind> {
    if details.get("truncation").is_some() || details["truncated"] == true {
        return None;
    }
    match tool {
        "grep" if details["output_mode"] == "content" && details["warnings"] == 0 => {
            return Some(Search);
        }
        "grep" if details["output_mode"] == "files_with_matches" && details["warnings"] == 0 => {
            return Some(Paths);
        }
        "ls" => return Some(Paths),
        "bash" => {}
        _ => return None,
    }
    let cmd = args["command"].as_str()?;
    if !cmd
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b" .:/_@-".contains(&c))
    {
        return None;
    }
    let words: Vec<_> = cmd.split_ascii_whitespace().collect();
    if words.iter().any(|arg| {
        matches!(
            *arg,
            "--" | "--list"
                | "--nocapture"
                | "--raw"
                | "--porcelain"
                | "-json"
                | "-z"
                | "-0"
                | "-f"
                | "-s"
                | "--showConfig"
                | "--listTests"
        ) || [
            "--json",
            "--message-format",
            "--format",
            "--output",
            "--reporter",
            "--color",
            "--capture",
            "--junit",
            "--collect-only",
        ]
        .iter()
        .any(|prefix| arg.starts_with(prefix))
    }) {
        return None;
    }
    match words.as_slice() {
        ["cargo", "test", ..] if cargo_test::eligible(cmd) => Some(CargoTest),
        ["cargo", "build" | "check" | "clippy", ..] => Some(Build),
        ["git", "status"] => Some(GitStatus),
        ["git", "log"] | ["git", "log", "-n", _] => Some(GitLog),
        ["npm" | "pnpm" | "yarn" | "bun", "install" | "ci" | "i", ..] | ["yarn"] => Some(Install),
        ["pytest", ..] | ["python" | "python3", "-m", "pytest", ..] => Some(Pytest),
        ["jest", ..] | ["npx" | "pnpm" | "bunx" | "yarn", "jest", ..] => Some(Jest),
        ["vitest", ..] | ["npx" | "pnpm" | "bunx" | "yarn", "vitest", ..] => Some(Vitest),
        ["go", "test", ..] => Some(Go),
        ["rg" | "grep", "-n" | "--line-number", _, ..]
            if words[2..].iter().all(|w| !w.starts_with('-')) =>
        {
            Some(Search)
        }
        ["find", _] | ["ls"] | ["ls", "-1"] | ["ls", "-1", _] | ["rg", "--files"] => Some(Paths),
        ["tsc" | "eslint", ..]
        | ["npx" | "pnpm" | "yarn" | "bunx", "tsc" | "eslint", ..]
        | ["ruff", "check", ..] => Some(Diagnostics),
        ["npm" | "pnpm" | "yarn" | "bun", "run" | "test", ..] | ["make", ..] => Some(Log),
        _ => None,
    }
}

impl Kind {
    pub(super) fn category(self) -> &'static str {
        match self {
            CargoTest | Build => "cargo",
            GitStatus | GitLog => "git",
            Install => "node",
            Pytest | Jest | Vitest | Go => "tests",
            Search | Paths => "search",
            Log => "logs",
            Diagnostics => "diagnostics",
        }
    }

    pub(super) fn compact(self, text: &str, failed: bool) -> Option<String> {
        if text.len() > crate::tools::DEFAULT_MAX_BYTES
            || text.lines().count() > crate::tools::DEFAULT_MAX_LINES
            || text.contains("[Showing lines ")
            || text.contains("[Showing last ")
            || text.contains("[truncated")
            || text.contains('\0')
        {
            return None;
        }
        if self == CargoTest {
            return cargo_test::compact(text, failed);
        }
        // Bash appends a status for failed calls. Preserve it verbatim.
        // Other error shapes (timeout, cancellation, tool error) pass through.
        if failed
            && !text
                .lines()
                .last()?
                .strip_prefix("Command exited with code ")?
                .parse::<i32>()
                .is_ok_and(|c| c != 0)
        {
            return None;
        }
        let mut body = match self {
            GitStatus if !failed && text.contains("Changes ") => group(text, status_row)?,
            GitLog if !failed && text.starts_with("commit ") => git_log(text),
            Search if !failed => group(text, search_row)?,
            Paths if !failed => format!(
                "[Shared path prefixes, indented suffixes]\n{}",
                group(text, path_row)?
            ),
            Diagnostics => group(text, diagnostic_row)?,
            // A failed runner can print arbitrary pass-shaped output before
            // its first failure marker. Only libtest has a separate parser
            // that proves the boundary between those two regions.
            Pytest | Jest | Vitest | Go if !failed => test_report(self, text)?,
            Build | Install | Log => log(self, text)?,
            _ => return None,
        };
        if !text.ends_with('\n') && body.ends_with('\n') {
            body.pop();
        }
        (body.len() < text.len()).then_some(body)
    }
}

// Only combine consecutive identical prefixes. Keep line numbers, ordering
// and duplicate matches. Unrecognised/context lines invalidate a search.
fn group(text: &str, split: fn(&str) -> Option<(&str, &str)>) -> Option<String> {
    let mut out = String::new();
    let mut previous = "";
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let (prefix, value) = split(line)?;
        if !prefix.is_empty() && prefix == previous {
            writeln!(out, "  {value}").ok()?;
        } else if !prefix.is_empty()
            && lines
                .peek()
                .and_then(|line| split(line))
                .is_some_and(|(next, _)| next == prefix)
        {
            writeln!(out, "{prefix}").ok()?;
            writeln!(out, "  {value}").ok()?;
        } else {
            writeln!(out, "{line}").ok()?;
        }
        previous = prefix;
    }
    Some(out)
}

fn search_row(line: &str) -> Option<(&str, &str)> {
    let (path, body) = line.split_once(':')?;
    let (n, _) = body.split_once(':')?;
    if path.is_empty() || n.parse::<usize>().ok()? == 0 {
        return None;
    }
    Some((&line[..=path.len()], body))
}

fn status_row(line: &str) -> Option<(&str, &str)> {
    for label in [
        "\tmodified:   ",
        "\tnew file:   ",
        "\tdeleted:    ",
        "\trenamed:    ",
    ] {
        if let Some(path) = line.strip_prefix(label) {
            return Some((label.trim_end(), path));
        }
    }
    Some(("", line))
}

fn path_row(line: &str) -> Option<(&str, &str)> {
    if line.is_empty() || line.contains(char::is_whitespace) {
        return None;
    }
    // Preserve a shared directory or long filename prefix, including
    // separators, so joining a heading and a leaf reproduces its spelling.
    let name = line.trim_end_matches('/');
    let cut = name.rfind('/').or_else(|| name.rfind(['_', '-']));
    Some(line.split_at(cut.map_or(0, |pos| pos + 1)))
}

// Keep every diagnostic and continuation in order. For example
// "src/app.ts(10,4): error TS1234: ..." and "src/app.py:10:4: ...".
fn diagnostic_row(line: &str) -> Option<(&str, &str)> {
    if let Some((path, rest)) = line.split_once('(')
        && let Some((pos, _)) = rest.split_once("): error TS")
        && let Some((row, col)) = pos.split_once(',')
        && row.parse::<usize>().is_ok()
        && col.parse::<usize>().is_ok()
    {
        return Some(line.split_at(path.len()));
    }
    search_row(line).or(Some(("", line)))
}

fn git_log(text: &str) -> String {
    let mut author = "";
    let mut out = String::new();
    for line in text.lines() {
        if line.starts_with("Author: ") && line == author {
            out.push_str("Author: (same)\n");
        } else {
            if line.starts_with("Author: ") {
                author = line
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn progress(line: &str) -> bool {
    let line = line.trim_start();
    (line.starts_with("Progress: resolved ")
        && line.contains(", reused ")
        && line.contains(", downloaded ")
        && !line.ends_with("done"))
        || line.starts_with("npm http fetch GET 200 ")
        || line.starts_with("npm http cache ") && line.ends_with("(cache hit)")
        || line.starts_with("npm timing ") && line.contains(" Completed in ")
}

fn build_progress(line: &str) -> bool {
    let mut words = line.split_whitespace();
    matches!(
        words.next(),
        Some("Checking" | "Compiling" | "Downloading" | "Downloaded")
    ) && words.next().is_some()
        && words.next().is_some_and(|s| {
            s.starts_with('v') && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
        })
}

fn seconds(value: &str) -> bool {
    value
        .strip_suffix('s')
        .and_then(|s| s.parse::<f64>().ok())
        .is_some_and(|n| n.is_finite() && n >= 0.0)
}

fn passed(kind: Kind, line: &str) -> bool {
    match kind {
        // Indentation matters. Console output in Jest is indented.
        Jest => line
            .strip_prefix("PASS ")
            .is_some_and(|path| path.contains('.') && !path.starts_with(char::is_whitespace)),
        Vitest => {
            line.trim_start().starts_with("✓ ") && line.contains(" test") && line.ends_with("ms")
        }
        Pytest => line.split_once(" PASSED").is_some_and(|(id, rest)| {
            id.contains("::")
                && !id.starts_with(char::is_whitespace)
                && (rest.is_empty()
                    || rest
                        .trim()
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix("%]"))
                        .and_then(|s| s.trim().parse::<u8>().ok())
                        .is_some_and(|n| n <= 100))
        }),
        Go => line
            .strip_prefix("ok")
            .and_then(|s| s.trim_start_matches(' ').strip_prefix('\t'))
            .and_then(|s| s.split_once('\t'))
            .is_some_and(|(package, time)| {
                !package.is_empty()
                    && !package.contains(char::is_whitespace)
                    && (time == "(cached)" || seconds(time))
            }),
        _ => false,
    }
}

fn valid_test_count(line: &str, kind: Kind) -> bool {
    let Some((n, _)) = line.split_once(' ') else {
        return false;
    };
    n.parse::<usize>().is_ok_and(|count| count > 0)
        && match kind {
            Jest => line == format!("{n} passed, {n} total"),
            Vitest => line == format!("{n} passed ({n})"),
            _ => false,
        }
}

// Only fold one contiguous table of passes. Validate what the runner
// counts: pytest cases, Jest suites, Vitest files. Go has no final total,
// so require every nonblank line to be a complete package summary.
fn test_report(kind: Kind, text: &str) -> Option<String> {
    let mut start = None;
    let mut end = 0;
    let mut count = 0;
    let mut offset = 0;
    for row in text.split_inclusive('\n') {
        let line = plain(row.trim_end_matches(['\r', '\n']));
        if passed(kind, &line) {
            if start.is_some() && end != offset {
                return None;
            }
            start.get_or_insert(offset);
            count += 1;
            end = offset + row.len();
        } else if !line.trim().is_empty()
            && (kind == Go
                || line.contains("FAIL")
                || line.contains("ERROR")
                || line.contains(" failed")
                || line.contains("× ")
                || line.contains("● "))
        {
            return None;
        }
        offset += row.len();
    }
    if count < 2 {
        return None;
    }
    let tail = &text[end..];
    let mut summary = tail
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(plain);
    let label = match kind {
        Go => "passing packages",
        Pytest => {
            let line = summary.next()?;
            let footer = line.trim_matches('=').trim();
            let duration = footer.strip_prefix(&format!("{count} passed in "))?;
            if !seconds(duration) || summary.next().is_some() {
                return None;
            }
            "passing tests"
        }
        Jest => {
            let suites = summary.next()?;
            let total = suites.strip_prefix("Test Suites:")?.trim();
            if total != format!("{count} passed, {count} total")
                || !valid_test_count(summary.next()?.strip_prefix("Tests:")?.trim(), kind)
            {
                return None;
            }
            "passing suites"
        }
        Vitest => {
            let files = summary.next()?;
            let total = files.trim_start().strip_prefix("Test Files")?.trim();
            if total != format!("{count} passed ({count})")
                || !valid_test_count(
                    summary.next()?.trim_start().strip_prefix("Tests ")?.trim(),
                    kind,
                )
            {
                return None;
            }
            "passing files"
        }
        _ => return None,
    };
    Some(format!(
        "{}[{count} {label} omitted]\n{tail}",
        &text[..start?]
    ))
}

// Shell capture can drop ESC and leave the rest of an SGR sequence.
// Ignore paired color codes only when matching progress/pass rows. Keep
// the original strings for all diagnostics and unmatched output.
fn plain(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains("[0m") && !line.contains("[39m") {
        return line.into();
    }
    let mut out = String::new();
    let mut rest = line;
    while let Some((left, right)) = rest.split_once('[') {
        if let Some((codes, tail)) = right.split_once('m')
            && codes.len() <= 16
            && codes.bytes().all(|b| b.is_ascii_digit() || b == b';')
        {
            out.push_str(left.trim_end_matches('\x1b'));
            rest = tail;
        } else {
            out.push_str(left);
            out.push('[');
            rest = right;
        }
    }
    out.push_str(rest);
    out.into()
}

fn log(kind: Kind, text: &str) -> Option<String> {
    let mut lines = text.lines().peekable();
    let mut out = String::new();
    while let Some(line) = lines.next() {
        let clean = plain(line);
        let removable = |s: &str| match kind {
            Build => build_progress(s),
            Install => progress(s),
            _ => false,
        };
        if removable(&clean) {
            let mut n = 1;
            let mut last = line;
            while let Some(next) = lines.next_if(|s| removable(&plain(s))) {
                n += 1;
                last = next;
            }
            if n == 1 {
                writeln!(out, "{line}").ok()?;
                continue;
            }
            writeln!(out, "[{} progress lines omitted]", n - 1).ok()?;
            writeln!(out, "{last}").ok()?;
            continue;
        }
        writeln!(out, "{line}").ok()?;
        if !clean.trim().is_empty() {
            let mut repeated = 0;
            while lines.next_if_eq(&line).is_some() {
                repeated += 1
            }
            if repeated > 0 {
                writeln!(out, "[previous line repeated {repeated} more times]").ok()?;
            }
        }
    }
    Some(out)
}
