//! Repository contracts that prose used to carry alone.
//!
//! Each test reads the working tree and fails when a document, a manifest, or
//! the RPC surface stops matching the code. Files come from `git ls-files`
//! (tracked plus untracked-not-ignored), so a gitignored scratch document
//! never counts and a new file counts before its first commit.
//!
//! Every test first runs its own checker on one example that must pass and one
//! that must fail — a checker that silently matches nothing fails here too —
//! and then on the repository.
//!
//! What none of this proves: that a documented contract is *right*.
//! `every_served_method_is_discoverable` shows a reader can find a method from
//! its page or its constant; nothing here compares the description with the
//! behavior.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde_json::Value;

// ---------------------------------------------------------------- plumbing

fn repo_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root")
    })
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// Repo-relative with forward slashes — the form failure messages print.
fn repo_rel(path: &Path) -> String {
    path.strip_prefix(repo_root())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn git_ls_files(tracked_only: bool) -> Vec<PathBuf> {
    let mut command = Command::new("git");
    command.args(["ls-files", "-z"]).current_dir(repo_root());
    if !tracked_only {
        command.args(["--cached", "--others", "--exclude-standard"]);
    }
    let out = command.output().expect("`git` on PATH");
    assert!(
        out.status.success(),
        "`git ls-files` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).expect("utf-8 paths");
    text.split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| repo_root().join(s))
        .collect()
}

/// Tracked plus untracked-not-ignored: everything a commit could include.
fn listed_files() -> &'static [PathBuf] {
    static FILES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    FILES.get_or_init(|| git_ls_files(false))
}

fn tracked_files() -> &'static [PathBuf] {
    static FILES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    FILES.get_or_init(|| git_ls_files(true))
}

fn has_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .is_some_and(|e| exts.iter().any(|x| e == *x))
}

fn line_of(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count() + 1
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `needle` occurs in `text` as a whole word (`[A-Za-z0-9_]` on both sides).
fn contains_word(text: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(i) = text[from..].find(needle) {
        let start = from + i;
        let end = start + needle.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
            return true;
        }
        from = end.max(start + 1);
    }
    false
}

/// Backticked spans in `text`: (byte offset of the opening backtick, content).
fn backticked(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = text[from..].find('`') {
        let start = from + i;
        match text[start + 1..].find('`') {
            Some(j) => {
                out.push((start, text[start + 1..start + 1 + j].to_owned()));
                from = start + 2 + j;
            }
            None => break,
        }
    }
    out
}

/// Intra-doc anchors in `text`: (byte offset, slug) for every `(#slug)`.
fn anchors(text: &str) -> Vec<(usize, String)> {
    text.match_indices("(#")
        .filter_map(|(i, _)| {
            let slug = text[i + 2..]
                .chars()
                .take_while(|c| *c != ')')
                .collect::<String>();
            (!slug.is_empty()).then_some((i, slug))
        })
        .collect()
}

fn blank_into(segment: &str, out: &mut String) {
    for c in segment.chars() {
        out.push(if c == '\n' { '\n' } else { ' ' });
    }
}

/// `text` with fenced and inline code blanked out; newlines are kept, so
/// offsets keep their line numbers.
fn without_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fenced = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            blank_into(line, &mut out);
        } else if fenced {
            blank_into(line, &mut out);
        } else {
            let mut rest = line;
            while let Some(i) = rest.find('`') {
                let (head, tail) = rest.split_at(i);
                out.push_str(head);
                match tail[1..].find('`') {
                    Some(j) => {
                        blank_into(&tail[..j + 2], &mut out);
                        rest = &tail[j + 2..];
                    }
                    None => {
                        out.push_str(tail);
                        rest = "";
                    }
                }
            }
            out.push_str(rest);
        }
    }
    out
}

struct Link {
    target: String,
    line: usize,
}

/// Inline links of the form `[text](target)` and `![alt](target)`.
fn markdown_links(text: &str) -> Vec<Link> {
    let bytes = text.as_bytes();
    let mut links = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut depth = 0;
            let mut close = i;
            while close < bytes.len() {
                match bytes[close] {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                close += 1;
            }
            if close + 1 < bytes.len() && bytes[close + 1] == b'(' {
                let mut open = 0;
                let mut end = close + 2;
                while end < bytes.len() {
                    match bytes[end] {
                        b'(' => open += 1,
                        b')' => {
                            if open == 0 {
                                break;
                            }
                            open -= 1;
                        }
                        _ => {}
                    }
                    end += 1;
                }
                if end < bytes.len() {
                    links.push(Link {
                        target: text[close + 2..end].trim().to_owned(),
                        line: line_of(text, i),
                    });
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    links
}

/// `a.md`, `../x/y.md#frag` → the path; anything with a scheme, a bare
/// fragment, or a protocol-relative URL is outside the repository.
fn link_path(target: &str) -> Option<&str> {
    let target = target.split_whitespace().next().unwrap_or("");
    if target.is_empty() || target.starts_with('#') || target.starts_with("//") {
        return None;
    }
    if let Some(c) = target.find(':')
        && target[..c]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "+-.".contains(ch))
    {
        return None;
    }
    let path = target.split('#').next().unwrap_or("");
    path.split('?').next()
}

fn broken_links(text: &str, exists: &dyn Fn(&str) -> bool) -> Vec<Link> {
    markdown_links(&without_code(text))
        .into_iter()
        .filter_map(|link| {
            let path = link_path(&link.target)?;
            (!exists(path)).then_some(link)
        })
        .collect()
}

// ---------------------------------------------------------------- decisions

/// `## <slug>` headings of `docs/DECISION.md`; `index` is not an entry.
fn decision_entries(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|l| l.strip_prefix("## "))
        .map(str::trim)
        .filter(|h| {
            *h != "index"
                && h.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
        .map(str::to_owned)
        .collect()
}

/// `ADR-<slug>` citations: (line, slug).
fn adr_slugs(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = text[from..].find("ADR-") {
        let start = from + i + 4;
        let slug = text[start..]
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
            .collect::<String>();
        if !slug.is_empty() {
            out.push((line_of(text, from + i), slug));
        }
        from = start;
    }
    out
}

fn slug_like(token: &str) -> bool {
    token.len() >= 10
        && token.contains('-')
        && token
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn commit_like(token: &str) -> bool {
    (7..=12).contains(&token.len())
        && token
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// Targets a supersession sentence names: (line, target). A target is a
/// `(#anchor)` or a slug-shaped backticked token, from `superseded` to the end
/// of that sentence.
fn supersession_targets(text: &str) -> Vec<(usize, String)> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = lower[from..].find("superseded") {
        let start = from + i;
        let rest = &text[start..];
        let stop = rest
            .char_indices()
            .find(|(i, c)| {
                *c == '.' && rest[i + 1..].chars().next().is_none_or(char::is_whitespace)
            })
            .map_or(rest.len(), |(i, _)| i);
        let sentence = &rest[..stop];
        for (_, anchor) in anchors(sentence) {
            out.push((line_of(text, start), anchor));
        }
        for (_, token) in backticked(sentence) {
            if slug_like(&token) {
                out.push((line_of(text, start), token));
            }
        }
        from = start + "superseded".len();
    }
    out
}

/// Slugs the index table lists under any page row.
fn indexed_slugs(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.lines().skip_while(|l| *l != "## Index").skip(1) {
        if line.trim() == "---" {
            break;
        }
        if line.starts_with('|') {
            out.extend(anchors(line).into_iter().map(|(_, slug)| slug));
        }
    }
    out
}

/// `#slug` anchors into `docs/DECISION.md` that name no entry: (line, slug).
/// Inside the log the target is bare (`(#slug)`); elsewhere it ends with
/// `DECISION.md#slug`.
fn dead_decision_anchors(
    text: &str,
    inside_the_log: bool,
    entries: &BTreeSet<String>,
) -> Vec<(usize, String)> {
    markdown_links(&without_code(text))
        .into_iter()
        .filter_map(|link| {
            let (file, slug) = link.target.split_once('#')?;
            let into_the_log = if inside_the_log {
                file.is_empty()
            } else {
                file.ends_with("DECISION.md")
            };
            (into_the_log && !entries.contains(slug)).then(|| (link.line, slug.to_owned()))
        })
        .collect()
}

// ---------------------------------------------------------- which checkout

/// Every path below is relative to the manifest directory this binary was
/// compiled in. Cargo judges a workspace crate fresh by the mtimes of the
/// files in its package directory, and two checkouts of one repository map
/// to the same unit: run from a target directory that another checkout
/// built last, this binary would read that checkout and pass or fail for
/// the wrong tree, silently.
#[test]
fn the_tests_read_the_checkout_that_built_them() {
    let built = Path::new(env!("CARGO_MANIFEST_DIR"));
    let run = std::env::var_os("CARGO_MANIFEST_DIR")
        .expect("cargo sets CARGO_MANIFEST_DIR for the test process");
    let run = Path::new(&run);
    let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    assert_eq!(
        resolved(built),
        resolved(run),
        "built in {} but run from {}: this binary came from another \
         checkout's build. Give this checkout a target directory of its own.",
        built.display(),
        run.display()
    );
}

#[test]
fn adr_citations_resolve() {
    let entries = decision_entries(
        "## Index\n\n| Page |\n\n---\n\n## git2-as-the-git-backend\n\n## one-two-three\n",
    );
    assert_eq!(
        entries,
        BTreeSet::from([
            "git2-as-the-git-backend".to_owned(),
            "one-two-three".to_owned()
        ]),
        "only `## <slug>` headings are entries"
    );
    // Built with `format!` so this file's own scan never reads the bad example.
    let missing = "no-such-".to_owned() + "entry-here";
    let good = "see ADR-git2-as-the-git-backend here";
    let bad = format!("see ADR-{missing}");
    let unresolved = |text: &str| -> Vec<String> {
        adr_slugs(text)
            .into_iter()
            .map(|(_, slug)| slug)
            .filter(|slug| !entries.contains(slug))
            .collect()
    };
    assert!(unresolved(good).is_empty(), "a cited entry must resolve");
    assert_eq!(
        unresolved(&bad),
        ["no-such-entry-here"],
        "an entry with no heading must be reported"
    );
    let anchors = format!("x [y](#git2-as-the-git-backend) [z](#{missing})");
    assert_eq!(
        dead_decision_anchors(&anchors, true, &entries),
        [(1, "no-such-entry-here".to_owned())],
        "an anchor into the log must name an entry"
    );
    let outside = format!("[d](../DECISION.md#{missing}) [e](other.md#{missing})");
    assert_eq!(
        dead_decision_anchors(&outside, false, &entries),
        [(1, "no-such-entry-here".to_owned())],
        "a link into the log from another document is checked; other files' anchors are not"
    );

    let decisions = read("docs/DECISION.md");
    let entries = decision_entries(&decisions);
    let mut problems = Vec::new();
    let mut cited = BTreeSet::new();
    for path in listed_files().iter().filter(|p| has_ext(p, &["md", "rs"])) {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let rel = repo_rel(path);
        for (line, slug) in adr_slugs(&text) {
            cited.insert(slug.clone());
            if !entries.contains(&slug) {
                problems.push(format!(
                    "{rel}:{line}: ADR-{slug} has no entry in docs/DECISION.md"
                ));
            }
        }
        if has_ext(path, &["md"]) {
            for (line, slug) in dead_decision_anchors(&text, rel == "docs/DECISION.md", &entries) {
                problems.push(format!("{rel}:{line}: #{slug} is not a decision entry"));
            }
        }
    }
    assert!(
        cited.len() >= 60,
        "the scanner must reach the citations ({} distinct slugs)",
        cited.len()
    );
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn supersession_targets_resolve() {
    let log = "## old-entry\n\n`abc1234`. Superseded by `new-entry-here`, then\n`third-entry-here`. What stays: nothing.\n";
    let entries = decision_entries("## new-entry-here\n\n## third-entry-here\n");
    let unresolved = |text: &str| -> Vec<String> {
        supersession_targets(text)
            .into_iter()
            .map(|(_, target)| target)
            .filter(|t| !entries.contains(t) && !commit_like(t))
            .collect()
    };
    assert!(
        unresolved(log).is_empty(),
        "a supersession target must be an entry or a commit"
    );
    assert_eq!(
        unresolved("Superseded by `an-entry-never-written`."),
        ["an-entry-never-written"],
        "a target with no entry must be reported"
    );

    let decisions = read("docs/DECISION.md");
    let entries = decision_entries(&decisions);
    let targets = supersession_targets(&decisions);
    assert!(
        targets.len() >= 5,
        "the scanner must reach the supersession lines ({} targets)",
        targets.len()
    );
    let problems: Vec<String> = targets
        .into_iter()
        .filter(|(_, t)| !entries.contains(t) && !commit_like(t))
        .map(|(line, t)| format!("docs/DECISION.md:{line}: supersession target `{t}` is neither an entry nor a commit"))
        .collect();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn decision_index_is_complete() {
    let log = "## Index\n\n| Page | Entries |\n| --- | --- |\n| [run-loop](subsystems/run-loop.md) | [a-first-entry](#a-first-entry) · [a-third-entry](#a-third-entry) |\n\n---\n\n## a-first-entry\n\n## a-second-entry\n\n## a-third-entry\n";
    let entries = decision_entries(log);
    let indexed = indexed_slugs(log);
    let gaps = |entries: &BTreeSet<String>, indexed: &BTreeSet<String>| -> Vec<String> {
        let mut out: Vec<String> = entries
            .difference(indexed)
            .map(|s| format!("{s} has no index row"))
            .collect();
        out.extend(
            indexed
                .difference(entries)
                .map(|s| format!("{s} is indexed but has no entry")),
        );
        out.sort();
        out
    };
    assert_eq!(
        gaps(&indexed, &indexed),
        Vec::<String>::new(),
        "a complete index reports nothing"
    );
    assert_eq!(
        gaps(&entries, &indexed),
        ["a-second-entry has no index row"],
        "an entry missing from the index must be reported"
    );

    let decisions = read("docs/DECISION.md");
    let (entries, indexed) = (decision_entries(&decisions), indexed_slugs(&decisions));
    assert!(
        entries.len() >= 90 && indexed.len() >= 90,
        "the scanner must reach the log ({} entries, {} indexed)",
        entries.len(),
        indexed.len()
    );
    let problems = gaps(&entries, &indexed);
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

// ---------------------------------------------------------------- workspace

#[derive(Clone)]
struct Package {
    name: String,
    manifest_dir: String,
    license: Option<String>,
    /// (dependency, kind) — `None` is a normal dependency, `Some("dev")` a dev one.
    deps: Vec<(String, Option<String>)>,
    /// (target name, kinds).
    targets: Vec<(String, Vec<String>)>,
}

fn workspace_packages() -> &'static [Package] {
    static PACKAGES: OnceLock<Vec<Package>> = OnceLock::new();
    PACKAGES.get_or_init(|| {
        let out = Command::new(env!("CARGO"))
            .args(["metadata", "--format-version", "1", "--no-deps"])
            .current_dir(repo_root())
            .output()
            .expect("cargo metadata");
        assert!(
            out.status.success(),
            "`cargo metadata` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: Value = serde_json::from_slice(&out.stdout).expect("cargo metadata JSON");
        json["packages"]
            .as_array()
            .expect("packages")
            .iter()
            .map(|p| {
                let string = |field: &str| p[field].as_str().map(str::to_owned);
                Package {
                    name: string("name").expect("package name"),
                    manifest_dir: Path::new(p["manifest_path"].as_str().expect("manifest_path"))
                        .parent()
                        .unwrap_or(repo_root())
                        .to_string_lossy()
                        .replace('\\', "/"),
                    license: string("license"),
                    deps: p["dependencies"]
                        .as_array()
                        .expect("dependencies")
                        .iter()
                        .map(|d| {
                            (
                                d["name"].as_str().expect("dependency name").to_owned(),
                                string_at(d, "kind"),
                            )
                        })
                        .collect(),
                    targets: p["targets"]
                        .as_array()
                        .expect("targets")
                        .iter()
                        .map(|t| {
                            (
                                t["name"].as_str().expect("target name").to_owned(),
                                t["kind"]
                                    .as_array()
                                    .expect("target kinds")
                                    .iter()
                                    .map(|k| k.as_str().expect("target kind").to_owned())
                                    .collect(),
                            )
                        })
                        .collect(),
                }
            })
            .collect()
    })
}

fn string_at(value: &Value, field: &str) -> Option<String> {
    value[field].as_str().map(str::to_owned)
}

fn package(name: &str, manifest_dir: &str, deps: &[(&str, Option<&str>)]) -> Package {
    Package {
        name: name.to_owned(),
        manifest_dir: manifest_dir.to_owned(),
        license: None,
        deps: deps
            .iter()
            .map(|(n, k)| (n.to_string(), k.map(str::to_owned)))
            .collect(),
        targets: Vec::new(),
    }
}

/// Packages outside `allowed_dir` that depend on `dependency` for anything
/// but their tests.
fn dependency_violations(packages: &[Package], dependency: &str, allowed_dir: &str) -> Vec<String> {
    packages
        .iter()
        .filter(|p| !p.manifest_dir.ends_with(allowed_dir))
        .filter(|p| {
            p.deps
                .iter()
                .any(|(name, kind)| name == dependency && kind.as_deref() != Some("dev"))
        })
        .map(|p| format!("{} depends on {dependency} outside {allowed_dir}", p.name))
        .collect()
}

#[test]
fn production_dependency_boundaries_hold() {
    let packages = [
        package(
            "holt-engine",
            "/repo/crates/engine",
            &[("git2", None), ("tempfile", Some("dev"))],
        ),
        package("holt-ui", "/repo/crates/ui", &[("git2", None)]),
    ];
    assert!(
        dependency_violations(&packages[..1], "git2", "crates/engine").is_empty(),
        "the adapter crate's own dependency is the boundary"
    );
    assert_eq!(
        dependency_violations(&packages, "git2", "crates/engine"),
        ["holt-ui depends on git2 outside crates/engine"],
        "the same dependency anywhere else must be reported"
    );

    let packages = workspace_packages();
    assert!(
        packages.len() >= 8,
        "the scanner must reach the workspace ({} packages)",
        packages.len()
    );
    let mut problems = Vec::new();
    for dependency in ["git2", "holt-core"] {
        problems.extend(dependency_violations(packages, dependency, "crates/engine"));
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

fn blank(out: &mut String, c: char) {
    out.push(if c == '\n' { '\n' } else { ' ' });
}

/// `source` with comments and the contents of string and char literals
/// blanked, newlines kept. What remains is code, so brackets pair up and a
/// `{`, `;`, or `=>` means what it says.
fn code_only(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        // `r"…"`, `r#"…"#`, and their `b` prefix: ends at the quote followed
        // by as many hashes as it opened with.
        let raw = c == 'r'
            && matches!(next, Some('"') | Some('#'))
            && (i == 0
                || !is_ident(chars[i - 1])
                || (chars[i - 1] == 'b' && (i < 2 || !is_ident(chars[i - 2]))));
        if raw {
            let hashes = chars[i + 1..].iter().take_while(|c| **c == '#').count();
            let closes = |k: usize| {
                chars.get(k) == Some(&'"')
                    && (0..hashes).all(|n| chars.get(k + 1 + n) == Some(&'#'))
            };
            let mut k = i + 2 + hashes;
            while k < chars.len() && !closes(k) {
                k += 1;
            }
            let end = (k + 1 + hashes).min(chars.len());
            for &d in &chars[i..end] {
                blank(&mut out, d);
            }
            i = end.max(i + 1);
        } else if c == '"' || (c == '\'' && is_char_literal(&chars, i)) {
            blank(&mut out, c);
            i += 1;
            while i < chars.len() {
                let d = chars[i];
                blank(&mut out, d);
                i += 1;
                if d == '\\' {
                    if let Some(&e) = chars.get(i) {
                        blank(&mut out, e);
                        i += 1;
                    }
                } else if d == c {
                    break;
                }
            }
        } else if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                blank(&mut out, chars[i]);
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                match (chars[i], chars.get(i + 1).copied()) {
                    ('/', Some('*')) => {
                        depth += 1;
                        blank(&mut out, '/');
                        blank(&mut out, '*');
                        i += 2;
                    }
                    ('*', Some('/')) => {
                        blank(&mut out, '*');
                        blank(&mut out, '/');
                        i += 2;
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    (d, _) => {
                        blank(&mut out, d);
                        i += 1;
                    }
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// A `'` at `i` opens a character literal (`'x'`, `'\n'`, `'\u{1F600}'`),
/// not a lifetime or a loop label.
fn is_char_literal(chars: &[char], i: usize) -> bool {
    match chars.get(i + 1) {
        Some('\\') => true,
        Some(&d) => d != '\'' && chars.get(i + 2) == Some(&'\''),
        None => false,
    }
}

/// The index of the `}` that closes the `{` at `open`.
fn matching_brace(code: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in code[open..].char_indices() {
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(open + i);
            }
        }
    }
    None
}

/// The text between the first brace at or after `from` and the one that
/// closes it — the body of the block that starts there.
fn block_after(code: &str, from: usize) -> Option<&str> {
    let open = from + code[from..].find('{')?;
    Some(&code[open + 1..matching_brace(code, open)?])
}

/// Whether a `cfg(...)` predicate holds only in test builds: `test`, or an
/// `all(...)` with such an argument. `any(target_os = "linux", test)` does
/// not qualify — the item exists outside tests too.
fn only_in_tests(predicate: &str) -> bool {
    let predicate = predicate.trim();
    if predicate == "test" {
        return true;
    }
    let arguments = |opener: &str| {
        predicate
            .strip_prefix(opener)
            .and_then(|rest| rest.strip_suffix(')'))
            .map(split_arguments)
    };
    if let Some(args) = arguments("all(") {
        return args.iter().any(|a| only_in_tests(a));
    }
    if let Some(args) = arguments("any(") {
        return !args.is_empty() && args.iter().all(|a| only_in_tests(a));
    }
    false
}

/// Comma-separated arguments of a `cfg(...)` predicate, top level only.
fn split_arguments(text: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                args.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    args.push(&text[start..]);
    args
}

/// In `code` (already `code_only`), the end of the item an attribute at `at`
/// introduces: past the item's remaining attributes and past its `{…}` body
/// or the `;` of a declaration.
fn attributed_item_end(code: &str, at: usize) -> usize {
    let mut i = at;
    while code[i..].starts_with("#[") {
        match code[i + 2..].find(']') {
            Some(n) => i += 2 + n + 1,
            None => return code.len(),
        }
        while matches!(code[i..].chars().next(), Some(c) if c.is_whitespace()) {
            i += 1;
        }
    }
    let mut depth = 0isize;
    for (n, c) in code[i..].char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            '{' if depth == 0 => return matching_brace(code, i + n).map_or(code.len(), |c| c + 1),
            ';' if depth == 0 => return i + n + 1,
            _ => {}
        }
    }
    code.len()
}

/// The source without the items a test-only `cfg` attribute introduces — the
/// module, function, or declaration the attribute sits on, and nothing else.
/// A `#[cfg(test)] mod tests;` line at the top of a file must not hide the
/// production code below it. Newlines are kept, so offsets keep their line
/// numbers.
fn production_part(source: &str) -> String {
    let code = code_only(source);
    let mut out = String::with_capacity(code.len());
    // How far `out` is filled, and how far the scan has looked: an
    // attribute for other builds moves the second and not the first.
    let mut filled = 0;
    let mut scan = 0;
    while let Some(n) = code[scan..].find("#[cfg(") {
        let at = scan + n;
        let Some(close) = code[at + 2..].find(']').map(|n| at + 2 + n) else {
            break;
        };
        // The predicate is what `cfg(` opened; the `]` closes the attribute.
        let predicate = code[at + "#[cfg(".len()..close]
            .strip_suffix(')')
            .unwrap_or("");
        if !only_in_tests(predicate) {
            scan = close + 1;
            continue;
        }
        let end = attributed_item_end(&code, at);
        out.push_str(&code[filled..at]);
        blank_into(&code[at..end], &mut out);
        filled = end;
        scan = end;
    }
    out.push_str(&code[filled..]);
    out
}

#[test]
fn a_test_attribute_hides_only_its_own_item() {
    // `crates/engine/src/tools.rs` declares a test-only module in its third
    // line and goes on for a thousand more. Cutting the file at the first
    // test attribute left all of that invisible; only the attributed item
    // may go.
    let source = r#"
use holt_engine::EngineConfig;
#[cfg(test)]
pub(crate) mod test_support;
fn bootstrap() { let _ = holt_engine::LocalEngine; }
#[cfg(test)]
mod inline {
    fn helper() { let _ = holt_engine::Hidden; }
}
// holt_engine::InAComment
fn after_block() { let _ = holt_engine::AfterBlock; }
#[cfg(all(test, unix))]
#[tokio::test]
async fn gated() { let _ = holt_engine::Gated; }
#[cfg(not(test))]
fn other_builds() { let _ = holt_engine::OtherBuilds; }
#[cfg(any(target_os = "linux", test))]
fn linux_or_tests() { let _ = holt_engine::LinuxOrTests; }
#[cfg(test)]
fn helper_declared();
fn literals(c: char) {
    let text = "holt_engine::InAString";
    if c == '{' { let _ = text; }
    let _ = holt_engine::Last;
}
"#;
    let sites = |source: &str| {
        engine_import_sites(&[("x.rs".to_owned(), production_part(source))])
            .into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        sites(source),
        [2, 5, 11, 16, 18, 24],
        "only the test-only items go: the declared module, the block module, the gated fn, the declared fn — not the code between or after them"
    );
    assert_eq!(
        sites(
            "fn f() { let _ = holt_engine::X; }
"
        ),
        [1],
        "a file without test attributes keeps every line"
    );
}

fn is_test_file(path: &str) -> bool {
    path.contains("/tests/")
        || path.contains("/benches/")
        || path.contains("/examples/")
        || Path::new(path)
            .file_stem()
            .is_some_and(|s| s.to_string_lossy().starts_with("test_support"))
}

/// (file, line) of every `git2::` path in production code that is not the
/// git module — test-only items and comments do not count.
fn git2_outside_git(sources: &[(String, String)]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for (path, source) in sources {
        let in_git_module = path.starts_with("crates/engine/src/git.rs")
            || path.starts_with("crates/engine/src/git/");
        if in_git_module {
            continue;
        }
        for (i, _) in production_part(source).match_indices("git2::") {
            out.push((path.clone(), line_of(source, i)));
        }
    }
    out
}

#[test]
fn git2_stays_in_engine_git() {
    let mut sources = vec![
        (
            "crates/engine/src/lib.rs".to_owned(),
            "fn f() {}\n#[cfg(test)]\nmod tests {\n    let _ = git2::Repository::init;\n}\n"
                .to_owned(),
        ),
        (
            "crates/engine/src/git.rs".to_owned(),
            "use git2::Repository;".to_owned(),
        ),
        (
            "crates/engine/src/rpc/git_surface.rs".to_owned(),
            "// git2::Repository stays out of this file\nlet x = 1;".to_owned(),
        ),
        (
            "crates/engine/src/tools.rs".to_owned(),
            "#[cfg(test)]\npub(crate) mod test_http;\nfn tools() {}\n".to_owned(),
        ),
    ];
    assert!(
        git2_outside_git(&sources).is_empty(),
        "test modules, comments, and the git module may name git2"
    );
    sources[2]
        .1
        .push_str("\nlet repo = git2::Repository::open(p)?;");
    sources[3]
        .1
        .push_str("fn surface() { let _ = git2::Repository::init; }\n");
    assert_eq!(
        git2_outside_git(&sources),
        [
            ("crates/engine/src/rpc/git_surface.rs".to_owned(), 3),
            ("crates/engine/src/tools.rs".to_owned(), 4),
        ],
        "git2 in any other production file must be reported — below a test-only module declaration too"
    );

    let sources: Vec<(String, String)> = listed_files()
        .iter()
        .filter(|p| has_ext(p, &["rs"]))
        .map(|p| repo_rel(p))
        .filter(|rel| !is_test_file(rel))
        .map(|rel| {
            let text = read(&rel);
            (rel, text)
        })
        .collect();
    assert!(
        sources.len() > 100,
        "the checker must reach the Rust sources ({} files)",
        sources.len()
    );
    let problems: Vec<String> = git2_outside_git(&sources)
        .into_iter()
        .map(|(file, line)| format!("{file}:{line}: git2 outside `engine::git` (move it into crates/engine/src/git.rs or git/)"))
        .collect();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

fn license_problems(packages: &[Package]) -> Vec<String> {
    let mut problems = Vec::new();
    let other = packages
        .iter()
        .find(|p| p.name == "holt-core")
        .and_then(|p| p.license.clone());
    match other.as_deref() {
        Some("MIT") => {}
        Some(other) => problems.push(format!("holt-core is licensed {other:?}, not \"MIT\"")),
        None => problems.push("holt-core declares no license".to_owned()),
    }
    let product = packages.iter().find(|p| p.name == "holt");
    if let Some(product) = product {
        for p in packages.iter().filter(|p| p.name != "holt-core") {
            if p.license != product.license {
                problems.push(format!(
                    "{} is licensed {:?}; every package but holt-core is {:?}",
                    p.name, p.license, product.license
                ));
            }
        }
    }
    problems
}

fn integration_test_targets(package: &Package) -> usize {
    package
        .targets
        .iter()
        .filter(|(_, kinds)| kinds.iter().any(|k| k == "test"))
        .count()
}

#[test]
fn core_keeps_the_mit_license_and_one_test_target() {
    let core = Package {
        name: "holt-core".to_owned(),
        manifest_dir: "/repo/crates/core".to_owned(),
        license: Some("MIT".to_owned()),
        deps: Vec::new(),
        targets: [("all".to_owned(), vec!["test".to_owned()])]
            .into_iter()
            .collect(),
    };
    let product = Package {
        name: "holt".to_owned(),
        manifest_dir: "/repo/apps/holt".to_owned(),
        license: Some("GPL-3.0".to_owned()),
        deps: Vec::new(),
        targets: Vec::new(),
    };
    let ui = Package {
        name: "holt-ui".to_owned(),
        license: Some("MIT".to_owned()),
        ..product.clone()
    };
    assert!(
        license_problems(&[product.clone(), core.clone()]).is_empty(),
        "core MIT and everything else under the product license is the stated exception"
    );
    assert_eq!(
        license_problems(&[product.clone(), core.clone(), ui]),
        ["holt-ui is licensed Some(\"MIT\"); every package but holt-core is Some(\"GPL-3.0\")"]
    );
    assert_eq!(integration_test_targets(&core), 1, "one `tests/all` target");
    let split = Package {
        targets: [
            ("a".to_owned(), vec!["test".to_owned()]),
            ("b".to_owned(), vec!["test".to_owned()]),
        ]
        .into_iter()
        .collect(),
        ..core.clone()
    };
    assert_eq!(
        integration_test_targets(&split),
        2,
        "a second top-level tests/*.rs is a second linked binary"
    );

    let packages = workspace_packages();
    let problems = license_problems(packages);
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    let core = packages
        .iter()
        .find(|p| p.name == "holt-core")
        .expect("holt-core");
    assert_eq!(
        integration_test_targets(core),
        1,
        "crates/core keeps ONE integration test target: add tests as a module under tests/all/"
    );
}

// ---------------------------------------------------------------- pages

const PAGE_SECTIONS: [&str; 4] = [
    "Responsibilities and sources of truth",
    "Runtime path",
    "Constraints, state, and failure behavior",
    "Verification",
];

fn anatomy_problems(page: &str) -> Vec<String> {
    let headings: Vec<&str> = page.lines().filter_map(|l| l.strip_prefix("## ")).collect();
    let mut problems: Vec<String> = PAGE_SECTIONS
        .iter()
        .filter(|s| !headings.iter().any(|h| h.contains(**s)))
        .map(|s| format!("no `## {s}` section"))
        .collect();
    if !page.lines().any(|l| l.starts_with("Not here:")) {
        problems.push("no `Not here:` fence paragraph".to_owned());
    }
    problems
}

fn pages() -> Vec<PathBuf> {
    listed_files()
        .iter()
        .filter(|p| {
            let rel = repo_rel(p);
            rel.starts_with("docs/subsystems/")
                && rel.ends_with(".md")
                && rel != "docs/subsystems/README.md"
        })
        .cloned()
        .collect()
}

#[test]
fn pages_keep_their_anatomy() {
    let whole = "# T\n\nNot here: x.\n\n## Responsibilities and sources of truth\n\n## Runtime path\n\n## Constraints, state, and failure behavior\n\n## Verification\n";
    assert!(anatomy_problems(whole).is_empty(), "the five parts pass");
    assert_eq!(
        anatomy_problems("# T\n\nNot here: x.\n\n## Runtime path\n"),
        [
            "no `## Responsibilities and sources of truth` section",
            "no `## Constraints, state, and failure behavior` section",
            "no `## Verification` section",
        ],
        "a missing part must be reported"
    );

    let readme = read("docs/subsystems/README.md");
    let mut problems = Vec::new();
    let all = pages();
    assert!(
        all.len() >= 15,
        "the scanner must reach the pages ({} found)",
        all.len()
    );
    for path in all {
        let page = std::fs::read_to_string(&path).unwrap_or_default();
        let rel = repo_rel(&path);
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        for problem in anatomy_problems(&page) {
            problems.push(format!("{rel}: {problem}"));
        }
        if !readme.contains(&format!("]({stem}.md)")) {
            problems.push(format!("{rel}: not listed in the README group table"));
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

/// Every Rust file a page can point at, indexed by its path inside the
/// crate's `src/` — so `rpc/run.rs` and `agent.rs` resolve the way the pages
/// write them.
struct SourceIndex {
    listed: &'static [PathBuf],
    by_src: BTreeMap<String, Vec<&'static Path>>,
}

fn source_index() -> &'static SourceIndex {
    static INDEX: OnceLock<SourceIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let listed = listed_files();
        let mut by_src: BTreeMap<String, Vec<&'static Path>> = BTreeMap::new();
        for path in listed.iter().filter(|p| has_ext(p, &["rs"])) {
            let rel = repo_rel(path);
            if let Some((_, rest)) = rel.split_once("/src/") {
                by_src.entry(rest.to_owned()).or_default().push(path);
            }
        }
        SourceIndex { listed, by_src }
    })
}

/// Resolve a page's source reference: repo-relative, page-relative, then
/// crate-`src`-relative — the engine's file first when several crates share
/// the path, otherwise only a unique match.
fn resolve_source<'a>(
    reference: &str,
    page_dir: &Path,
    index: &'a SourceIndex,
) -> Option<&'a Path> {
    for candidate in [repo_root().join(reference), page_dir.join(reference)] {
        if let Ok(found) = candidate.canonicalize() {
            return index
                .listed
                .iter()
                .find(|f| Path::new(f) == found.as_path())
                .map(|f| &**f);
        }
    }
    let matches = index.by_src.get(reference)?.as_slice();
    matches
        .iter()
        .find(|p| repo_rel(p).starts_with("crates/engine/src/"))
        .or(match matches {
            [one] => Some(one),
            _ => None,
        })
        .copied()
}

/// Parenthesized groups made only of backticked tokens — "(`A`, `B`)":
/// (byte offset of the `(`, tokens).
fn symbol_groups(text: &str) -> Vec<(usize, Vec<String>)> {
    let mut out = Vec::new();
    for (open, _) in text.match_indices("(`") {
        let mut tokens = Vec::new();
        let mut i = open + 2;
        while let Some(end) = text[i..].find('`') {
            tokens.push(text[i..i + end].to_owned());
            i += end + 1;
            let rest = text[i..].trim_start();
            let next = [",", "and ", "or "]
                .iter()
                .find_map(|sep| rest.strip_prefix(sep).map(str::trim_start));
            match next {
                Some(next) if next.starts_with('`') => i = text.len() - next.len() + 1,
                _ => break,
            }
        }
        if !tokens.is_empty() && text[i..].starts_with(')') {
            out.push((open, tokens));
        }
    }
    out
}

/// The `.rs` path a symbol group annotates: the link or backticked path that
/// ends right before the group's `(`.
fn source_reference_before(text: &str, open: usize) -> Option<String> {
    let before = text[..open].trim_end();
    let close = before.len();
    let path = |token: &str| {
        token
            .split('#')
            .next()
            .filter(|p| p.ends_with(".rs"))
            .map(str::to_owned)
    };
    match before.chars().next_back()? {
        ')' => path(&before[before[..close - 1].rfind('(')? + 1..close - 1]),
        '`' => path(&before[before[..close - 1].rfind('`')? + 1..close - 1]),
        _ => None,
    }
}

fn symbol_tokens(group: &[String]) -> Vec<String> {
    group
        .iter()
        .flat_map(|token| token.split("::"))
        .map(|part| part.trim().trim_end_matches("()").trim())
        .filter(|part| {
            !part.is_empty()
                && !part.starts_with(|c: char| c.is_ascii_digit())
                && !part.contains(['.', ' ', '(', ')', '/'])
        })
        .map(str::to_owned)
        .collect()
}

/// Symbols a page's source tables name that the source does not hold, and
/// source references that do not resolve — `source_text` maps a reference to
/// the file's text.
fn missing_symbols(page: &str, source_text: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = Vec::new();
    for (open, group) in symbol_groups(page) {
        let Some(reference) = source_reference_before(page, open) else {
            continue;
        };
        let Some(text) = source_text(&reference) else {
            out.push(format!("{reference}: source does not resolve"));
            continue;
        };
        for token in symbol_tokens(&group) {
            if !contains_word(&text, &token) {
                out.push(format!("{reference}: `{token}` not found"));
            }
        }
    }
    out
}

#[test]
fn page_source_symbols_resolve() {
    let page = "| A | x | [`src/lib.rs`](../../crates/x/src/lib.rs) (`alpha`, `S::beta`) |\n| B | y | `gone.rs` (`gamma`) |\n";
    let lib = "fn alpha() {} struct S; impl S { fn beta() {} }";
    let no_gone = |name: &str| (name.ends_with("src/lib.rs")).then(|| lib.to_owned());
    let renamed = |name: &str| {
        Some(if name.ends_with("src/lib.rs") {
            lib.to_owned()
        } else {
            "fn other() {}".to_owned()
        })
    };
    let whole = |name: &str| {
        Some(if name.ends_with("src/lib.rs") {
            lib.to_owned()
        } else {
            "fn gamma() {}".to_owned()
        })
    };
    assert_eq!(
        missing_symbols(page, &no_gone),
        ["gone.rs: source does not resolve"],
        "an unresolved source must be reported"
    );
    assert_eq!(
        missing_symbols(page, &renamed),
        ["gone.rs: `gamma` not found"],
        "a renamed symbol must be reported"
    );
    assert_eq!(
        missing_symbols("| S | x | `src/lib.rs` (`alpha` and `gone`) |", &whole),
        ["src/lib.rs: `gone` not found"],
        "an and-separated group is read to its last token"
    );
    assert!(
        missing_symbols(page, &whole).is_empty(),
        "present sources and symbols pass"
    );

    let index = source_index();
    let mut problems = Vec::new();
    let mut checked = 0;
    let mut resolved = 0;
    for path in pages() {
        let page = std::fs::read_to_string(&path).unwrap_or_default();
        let rel = repo_rel(&path);
        let page_dir = path.parent().unwrap_or(repo_root()).to_path_buf();
        let source_text = |reference: &str| {
            resolve_source(reference, &page_dir, index).map(|source| read(&repo_rel(source)))
        };
        for problem in missing_symbols(&page, &source_text) {
            problems.push(format!("{rel}: {problem}"));
        }
        for (open, group) in symbol_groups(&page) {
            if let Some(reference) = source_reference_before(&page, open)
                && resolve_source(&reference, &page_dir, index).is_some()
            {
                checked += symbol_tokens(&group).len();
                resolved += 1;
            }
        }
    }
    assert!(
        resolved >= 15 && checked >= 60,
        "the checker must reach the pages' source tables ({resolved} groups, {checked} symbols)"
    );
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

fn verification_section(text: &str) -> Option<&str> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_end() == "## Verification" {
            let rest = &text[offset..];
            let end = rest.find("\n## ").unwrap_or(rest.len());
            return Some(&rest[..end]);
        }
        offset += line.len();
    }
    None
}

/// One line of a Verification block, continuations joined.
fn verification_commands(section: &str) -> Vec<String> {
    let starts_command = |line: &str| {
        ["cargo ", "python3 ", "scripts/", "bash "]
            .iter()
            .any(|p| line.starts_with(p))
    };
    let mut commands = Vec::new();
    let mut current = String::new();
    let mut continuing = false;
    for line in section.lines() {
        let trimmed = line.trim();
        if continuing {
            current = format!("{} {trimmed}", current.trim_end());
        } else if starts_command(trimmed) {
            if !current.is_empty() {
                commands.push(std::mem::take(&mut current));
            }
            current = trimmed.to_owned();
        } else if trimmed.is_empty() && !current.is_empty() {
            commands.push(std::mem::take(&mut current));
        } else {
            continue;
        }
        continuing = current.ends_with('\\');
        if continuing {
            current.pop();
        }
    }
    if !current.is_empty() {
        commands.push(current);
    }
    commands
}

fn command_problems(
    command: &str,
    packages: &BTreeSet<String>,
    script_exists: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    let words: Vec<&str> = command.split_whitespace().collect();
    if let Some(flag) = words.iter().position(|w| *w == "-p" || *w == "--package") {
        if let Some(name) = words.get(flag + 1)
            && !packages.contains(*name)
        {
            problems.push(format!("unknown package `{name}`"));
        }
    } else if command.starts_with("cargo ")
        && !words.iter().any(|w| *w == "--workspace" || *w == "--all")
    {
        problems.push("names neither `-p <package>` nor `--workspace`".to_owned());
    }
    for word in &words {
        if let Some(script) = word.strip_prefix("scripts/")
            && !script_exists(script)
        {
            problems.push(format!("missing script `scripts/{script}`"));
        }
    }
    problems
}

#[test]
fn verification_commands_name_real_targets() {
    let packages = BTreeSet::from(["holt-engine".to_owned(), "holt-core".to_owned()]);
    let scripts = |s: &str| s == "x.py";
    assert!(
        command_problems("cargo test -p holt-engine store", &packages, &scripts).is_empty(),
        "a real package passes"
    );
    assert_eq!(
        command_problems("cargo test -p holt-nothing x", &packages, &scripts),
        ["unknown package `holt-nothing`"],
        "a package that does not exist must be reported"
    );
    assert_eq!(
        command_problems("cargo test", &packages, &scripts),
        ["names neither `-p <package>` nor `--workspace`"],
        "an unpinned cargo command must be reported"
    );
    assert_eq!(
        command_problems("python3 scripts/gone.py", &packages, &scripts),
        ["missing script `scripts/gone.py`"]
    );
    let section = "## Verification\n\n```sh\ncargo test -p holt-engine store \\\n  space\n```\n\nProse.\n\n## Next\n";
    assert_eq!(
        verification_commands(verification_section(section).unwrap_or("")),
        ["cargo test -p holt-engine store space"]
    );

    let packages = workspace_packages()
        .iter()
        .map(|p| p.name.clone())
        .collect();
    let scripts = |script: &str| repo_root().join("scripts").join(script).exists();
    let mut problems = Vec::new();
    let mut checked = 0;
    for path in pages()
        .into_iter()
        .chain([repo_root().join("docs/subsystems/README.md")])
    {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let Some(section) = verification_section(&text) else {
            continue;
        };
        for command in verification_commands(section) {
            checked += 1;
            for problem in command_problems(&command, &packages, &scripts) {
                problems.push(format!("{}: `{command}` {problem}", repo_rel(&path)));
            }
        }
    }
    assert!(
        checked > 50,
        "the checker must reach the pages' commands (checked {checked})"
    );
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

// ---------------------------------------------------------------- lessons

/// Entry bullets of `docs/RETROS.md`: from `## Entries` to `## Moved`, wrapped
/// lines joined with a space.
fn retros_bullets(text: &str) -> Vec<String> {
    let start = text.find("\n## Entries").map_or(0, |i| i + 1);
    let rest = &text[start..];
    let end = rest.find("\n## Moved").unwrap_or(rest.len());
    let mut bullets = Vec::new();
    let mut current = String::new();
    for line in rest[..end].lines() {
        if line.starts_with("- ") {
            if !current.is_empty() {
                bullets.push(std::mem::take(&mut current));
            }
            current = line.to_owned();
        } else if !current.is_empty() {
            current.push(' ');
            current.push_str(line.trim());
        }
    }
    if !current.is_empty() {
        bullets.push(current);
    }
    bullets
}

fn looks_like_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
}

/// Why a lesson bullet breaks the RETROS format, if it does: every bullet
/// carries a `Seen N× (dates)` counter, the count equals the number of
/// distinct days listed, and a lesson seen on three days belongs in
/// CODE-STANDARDS.md, not here.
fn counter_problem(bullet: &str) -> Option<String> {
    // Absent, cut short, or inconsistent: each is a problem, and `None`
    // means the bullet is well formed — nothing else.
    let absent = || Some("no `Seen N× (dates)` counter".to_owned());
    let malformed = |what: &str| Some(format!("malformed `Seen N× (dates)` counter: {what}"));
    let Some(at) = bullet.rfind("Seen ") else {
        return absent();
    };
    let tail = &bullet[at + 5..];
    let digits = tail.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return absent();
    }
    let Ok(seen) = tail[..digits].parse::<usize>() else {
        return malformed("the count overflows");
    };
    let Some(after_count) = tail[digits..].trim_start().strip_prefix('×') else {
        return malformed("no `×` after the count");
    };
    let Some(list) = after_count.trim_start().strip_prefix('(') else {
        return malformed("no `(` before the days");
    };
    let Some(close) = list.find(')') else {
        return malformed("no `)` after the days");
    };
    let dates: Vec<&str> = list[..close]
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .collect();
    if dates.iter().any(|d| !looks_like_date(d)) {
        return Some(format!("`{list}` is not a `YYYY-MM-DD` list"));
    }
    let distinct = dates.iter().collect::<BTreeSet<_>>().len();
    if seen != distinct {
        return Some(format!(
            "counter says {seen}× but lists {distinct} distinct day(s)"
        ));
    }
    if seen >= 3 {
        return Some(
            "seen on three days: promote it into docs/CODE-STANDARDS.md and leave a Moved note"
                .to_owned(),
        );
    }
    None
}

#[test]
fn retros_counters_match_their_dates() {
    assert_eq!(
        counter_problem("Rule. Why. (abc1234). Seen 2× (2026-01-01, 2026-01-02)."),
        None
    );
    assert_eq!(
        counter_problem("Rule. Why. Seen 2× (2026-01-01, 2026-01-01)."),
        Some("counter says 2× but lists 1 distinct day(s)".to_owned()),
        "a counter larger than its days must be reported"
    );
    assert_eq!(
        counter_problem("Rule. Why. (abc1234)."),
        Some("no `Seen N× (dates)` counter".to_owned()),
        "a lesson whose counter was deleted must be reported"
    );
    for (bullet, what) in [
        (
            "Rule. Seen 2 (2026-01-01, 2026-01-02).",
            "no `×` after the count",
        ),
        (
            "Rule. Seen 2× 2026-01-01, 2026-01-02).",
            "no `(` before the days",
        ),
        (
            "Rule. Seen 2× (2026-01-01, 2026-01-02.",
            "no `)` after the days",
        ),
    ] {
        assert_eq!(
            counter_problem(bullet),
            Some(format!("malformed `Seen N× (dates)` counter: {what}")),
            "a counter cut short must be reported, not read as absent trouble"
        );
    }
    assert_eq!(
        counter_problem("Rule. Seen 2x (2026-01-01, 2026-01-02)."),
        Some("malformed `Seen N× (dates)` counter: no `×` after the count".to_owned()),
        "an ASCII `x` is not the separator"
    );

    let retros = read("docs/RETROS.md");
    let bullets = retros_bullets(&retros);
    assert!(
        bullets.len() > 10,
        "the checker must reach the entries (found {})",
        bullets.len()
    );
    let problems: Vec<String> = bullets
        .iter()
        .filter_map(|b| counter_problem(b).map(|p| format!("{}: {p}", first_words(b, 8))))
        .collect();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

fn first_words(text: &str, n: usize) -> String {
    text.split_whitespace()
        .take(n)
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- RPC surface

struct Method {
    const_name: String,
    name: String,
    /// The constant's block of consecutive `///` / `pub const` lines has a
    /// doc comment — a sibling's group doc counts.
    documented: bool,
}

/// The `pub mod methods` constants of `crates/rpc/src/lib.rs`.
fn rpc_methods(lib: &str) -> Vec<Method> {
    let start = lib.find("pub mod methods {").expect("pub mod methods");
    let body = &lib[start..];
    let end = body[1..].find("\n}").map_or(body.len(), |i| i + 1);
    let mut methods = Vec::new();
    let mut documented = false;
    for line in body[..end].lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("///") {
            documented = true;
        } else if let Some(decl) = trimmed.strip_prefix("pub const ") {
            let (const_name, value) = decl.split_once(": &str = ").expect("const shape");
            let name = value
                .trim()
                .strip_prefix('"')
                .and_then(|rest| rest.split('"').next())
                .unwrap_or("")
                .to_owned();
            methods.push(Method {
                const_name: const_name.trim().to_owned(),
                name,
                documented,
            });
        } else if !trimmed.starts_with("//") {
            documented = false;
        }
    }
    methods
}

/// Every `methods::<CONST>` a text names.
fn consts_named_in(source: &str) -> BTreeSet<String> {
    source
        .match_indices("methods::")
        .filter_map(|(i, _)| {
            let name = source[i + "methods::".len()..]
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                .collect::<String>();
            (!name.is_empty()).then_some(name)
        })
        .collect()
}

/// The constants the engine's dispatch has an arm for: the alternatives of
/// every pattern in the one `match method` of
/// `impl RpcService for EngineService`. A handler that looks at `method`
/// again — the terminal close routes two constants through one arm and
/// tells them apart below it — is not what serves a method: delete one
/// constant from the arm and the engine answers `UnknownMethod` for it
/// while the handler still names it.
///
/// `Err` lists every arm that is neither a `methods::` constant nor the
/// final `_` fallback, so a dispatch this scan cannot read fails loudly
/// instead of counting nothing.
fn dispatched_consts(source: &str) -> Result<BTreeSet<String>, Vec<String>> {
    let code = code_only(&production_part(source));
    fn body<'a>(header: &str, code: &'a str) -> Option<&'a str> {
        code.find(header)
            .and_then(|at| block_after(code, at + header.len()))
    }
    let Some(impl_body) = body("impl RpcService for EngineService", &code) else {
        return Err(vec!["no `impl RpcService for EngineService`".to_owned()]);
    };
    let Some(handle_at) = impl_body.find("fn handle(") else {
        return Err(vec!["the impl has no `fn handle`".to_owned()]);
    };
    let after_handle = &impl_body[handle_at..];
    let Some(match_at) = after_handle.find("match method {") else {
        return Err(vec!["`handle` has no `match method`".to_owned()]);
    };
    if after_handle[..match_at].matches("fn ").count() > 1 {
        return Err(vec![
            "another function sits between `handle` and its `match method`".to_owned(),
        ]);
    }
    let Some(arms) = block_after(after_handle, match_at + "match method ".len()) else {
        return Err(vec![
            "the dispatch's `match method` is never closed".to_owned(),
        ]);
    };

    let mut dispatched = BTreeSet::new();
    let mut problems = Vec::new();
    let mut pattern = String::new();
    let mut block_body = None;
    let mut depth = 0usize;
    let mut wildcard_last = false;
    let mut chars = arms.chars().peekable();
    while let Some(c) = chars.next() {
        match block_body {
            // Collecting an arm's pattern up to its `=>`.
            None => {
                if c == '>' && pattern.ends_with('=') {
                    pattern.pop();
                    let named = consts_named_in(&pattern);
                    wildcard_last = named.is_empty() && pattern.trim() == "_";
                    if named.is_empty() && !wildcard_last {
                        problems.push(format!(
                            "arm `{}` is neither a `methods::` constant nor the `_` fallback",
                            pattern.trim()
                        ));
                    }
                    dispatched.extend(named);
                    block_body =
                        Some(chars.clone().find(|c| !c.is_ascii_whitespace()) == Some('{'));
                    depth = 0;
                    pattern.clear();
                } else {
                    pattern.push(c);
                }
            }
            // Inside an arm's body: only a depth-0 `,` (expression) or the
            // `}` that closes the block ends it.
            Some(block) => {
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                if (block && c == '}' && depth == 0) || (!block && c == ',' && depth == 0) {
                    block_body = None;
                }
            }
        }
    }
    // What follows the last arm is whitespace — in any line ending — and
    // nothing else.
    if !wildcard_last
        || !pattern
            .trim_matches(|c: char| c.is_ascii_whitespace() || c == ',')
            .is_empty()
    {
        problems.push("the dispatch does not end in a `_ => … UnknownMethod` arm".to_owned());
    }
    match problems.is_empty() {
        true => Ok(dispatched),
        false => Err(problems),
    }
}

/// The RPC surface as the repository holds it.
struct Surface {
    methods: Vec<Method>,
    /// Constants with an arm in the engine's dispatch.
    dispatched: BTreeSet<String>,
    pages: String,
}

impl Surface {
    fn served(&self) -> BTreeSet<String> {
        self.methods
            .iter()
            .filter(|m| self.dispatched.contains(&m.const_name))
            .map(|m| m.name.clone())
            .collect()
    }

    /// Methods with no arm in the engine's dispatch — the ones it answers
    /// `UnknownMethod`.
    fn unserved(&self) -> BTreeSet<String> {
        self.methods
            .iter()
            .filter(|m| !self.dispatched.contains(&m.const_name))
            .map(|m| m.name.clone())
            .collect()
    }
}

/// Guards against a checker that silently reads nothing: every constant the
/// dispatch names is declared, and most constants are served.
fn surface() -> &'static Surface {
    static SURFACE: OnceLock<Surface> = OnceLock::new();
    SURFACE.get_or_init(|| {
        let methods = rpc_methods(&read("crates/rpc/src/lib.rs"));
        let dispatched = dispatched_consts(&read("crates/engine/src/rpc.rs"))
            .unwrap_or_else(|problems| panic!("crates/engine/src/rpc.rs: {}", problems.join("\n")));
        let surface = Surface {
            methods,
            dispatched,
            pages: page_corpus(),
        };
        let declared: BTreeSet<String> = surface
            .methods
            .iter()
            .map(|m| m.const_name.clone())
            .collect();
        let stray: Vec<&String> = surface.dispatched.difference(&declared).collect();
        assert!(
            stray.is_empty(),
            "the dispatch names constants rpc::methods does not declare: {stray:?}"
        );
        assert!(
            surface.methods.len() >= 150,
            "the scanner must reach the method table ({} constants)",
            surface.methods.len()
        );
        let served = surface.served();
        assert!(
            served.len() >= 100,
            "the scanner must reach the dispatch ({} served)",
            served.len()
        );
        surface
    })
}

/// Methods of `methods` whose constant `dispatched` lacks.
fn unserved_names(methods: &[Method], dispatched: &BTreeSet<String>) -> BTreeSet<String> {
    methods
        .iter()
        .filter(|m| !dispatched.contains(&m.const_name))
        .map(|m| m.name.clone())
        .collect()
}

/// Declared in `rpc::methods` for a later or different backend. The engine
/// answers `UnknownMethod`; `ARCHITECTURE.md` says why, and
/// `ui_calls_no_unserved_method` holds the one call site that remains.
const DELIBERATELY_UNSERVED: [&str; 20] = [
    "AddRepo",
    "CloneRepo",
    "CompleteSignIn",
    "CreateOrg",
    "CreateRepo",
    "CreateWorktree",
    "DeleteWorktree",
    "ImportLocalWorkspace",
    "ListOrgs",
    "ListRepos",
    "LocalImportStatus",
    "ReadAttachmentChunk",
    "RetryDelivery",
    "SelectOrg",
    "SignIn",
    "SignInHeadless",
    "SignOut",
    "StopEngine",
    "UploadChunk",
    "UploadCommit",
];

#[test]
fn unserved_methods_match_the_allowlist() {
    // An arm of the dispatch serves a method; a mention in a handler does
    // not. Closing terminals routes two constants through one arm, and the
    // handler tells them apart by reading `method` again — so with
    // `CLOSE_TERMINAL` deleted from the arm the engine answers
    // `UnknownMethod` for it while the handler still names it.
    let dispatch = r#"
        impl RpcService for EngineService {
            async fn handle(&self, method: &str, params: Value) -> Result<RpcReply, RpcError> {
                match method {
                    methods::ENGINE_INFO => match self.info() {
                        Ok(info) => RpcReply::value(&info),
                        Err(message) => Err(RpcError::Failed(message)),
                    },
                    methods::CLOSE_ALL_TERMINALS => self.close_terminal(method, params).await,
                    _ => Err(RpcError::UnknownMethod(method.to_string())),
                }
            }
        }
        impl EngineService {
            async fn close_terminal(&self, method: &str, params: Value) -> RpcReply {
                if method == methods::CLOSE_TERMINAL {
                    self.terminals.close_one(params)
                } else {
                    self.terminals.close_all()
                }
            }
        }
    "#;
    let one_arm = BTreeSet::from(["ENGINE_INFO".to_owned(), "CLOSE_ALL_TERMINALS".to_owned()]);
    assert_eq!(
        dispatched_consts(dispatch),
        Ok(one_arm.clone()),
        "a handler that still names CLOSE_TERMINAL does not serve it"
    );
    // A checkout with CRLF line endings (core.autocrlf=true on Windows)
    // reads the same: what follows the last arm is whitespace there too.
    let crlf = dispatch.replace('\n', "\r\n");
    assert_eq!(
        dispatched_consts(&crlf),
        Ok(one_arm.clone()),
        "CRLF line endings must not read as a dispatch without the fallback"
    );
    let lib = "pub mod methods {\n    pub const ENGINE_INFO: &str = \"EngineInfo\";\n    pub const CLOSE_TERMINAL: &str = \"CloseTerminal\";\n    pub const CLOSE_ALL_TERMINALS: &str = \"CloseAllTerminals\";\n    pub const RETRY_DELIVERY: &str = \"RetryDelivery\";\n}\n";
    let methods = rpc_methods(lib);
    assert_eq!(
        unserved_names(&methods, &one_arm),
        BTreeSet::from(["CloseTerminal".to_owned(), "RetryDelivery".to_owned()]),
        "a constant its dispatch arm dropped is unserved"
    );
    let both = dispatch.replacen(
        "methods::CLOSE_ALL_TERMINALS =>",
        "methods::CLOSE_TERMINAL | methods::CLOSE_ALL_TERMINALS =>",
        1,
    );
    assert_eq!(
        unserved_names(&methods, &dispatched_consts(&both).unwrap()),
        BTreeSet::from(["RetryDelivery".to_owned()]),
        "an or-pattern serves each constant it names"
    );
    let problems =
        dispatched_consts(&dispatch.replacen("methods::ENGINE_INFO =>", "\"EngineInfo\" =>", 1))
            .unwrap_err();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("is neither a `methods::` constant")),
        "an arm this scan cannot read must be reported: {problems:?}"
    );
    let problems = dispatched_consts(&dispatch.replacen(
        "_ => Err(RpcError::UnknownMethod",
        "methods::RETRY_DELIVERY => Err(RpcError::UnknownMethod",
        1,
    ))
    .unwrap_err();
    assert!(
        problems.iter().any(|p| p.contains("does not end in a `_")),
        "a dispatch without the fallback must be reported: {problems:?}"
    );

    let methods = rpc_methods(&read("crates/rpc/src/lib.rs"));
    let all: BTreeSet<String> = methods.iter().map(|m| m.const_name.clone()).collect();
    assert!(
        unserved_names(&methods, &all).is_empty(),
        "every constant with an arm is served"
    );
    assert!(
        unserved_names(&methods, &BTreeSet::new()).contains("RetryDelivery"),
        "a constant with no arm is unserved"
    );

    let unserved = surface().unserved();
    let expected: BTreeSet<String> = DELIBERATELY_UNSERVED
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut problems: Vec<String> = unserved
        .difference(&expected)
        .map(|n| format!("`{n}` is declared but the engine's dispatch has no arm for it: serve it, or add it to DELIBERATELY_UNSERVED and to ARCHITECTURE.md"))
        .collect();
    problems.extend(expected.difference(&unserved).map(|n| {
        format!("`{n}` is now served: remove it from DELIBERATELY_UNSERVED and from the unserved sentence in ARCHITECTURE.md")
    }));
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

/// (file, line, what) for every reference to an unserved method — by constant
/// or by its name in a string literal — outside the listed `(file, constant)`
/// exceptions.
fn unserved_call_sites(
    sources: &[(String, String)],
    unserved: &[(String, String)],
    exceptions: &[(&str, &str)],
) -> Vec<(String, usize, String)> {
    let mut out = Vec::new();
    for (path, source) in sources {
        for (const_name, name) in unserved {
            let allowed = exceptions
                .iter()
                .any(|(file, allowed_const)| path.as_str() == *file && const_name == allowed_const);
            if allowed {
                continue;
            }
            let patterns = [format!("methods::{const_name}"), format!("\"{name}\"")];
            for pattern in &patterns {
                for (i, _) in source.match_indices(pattern.as_str()) {
                    out.push((path.clone(), line_of(source, i), pattern.clone()));
                }
            }
        }
    }
    out
}

#[test]
fn ui_calls_no_unserved_method() {
    let unserved = [("RETRY_DELIVERY".to_owned(), "RetryDelivery".to_owned())];
    let sources = [
        (
            "ui/a.rs".to_owned(),
            "client.call(methods::ENGINE_INFO, p)".to_owned(),
        ),
        (
            "ui/transcript.rs".to_owned(),
            "call(methods::RETRY_DELIVERY, p); call(\"RetryDelivery\", p)".to_owned(),
        ),
    ];
    let sites = |exceptions: &[(&str, &str)]| unserved_call_sites(&sources, &unserved, exceptions);
    assert!(
        sites(&[("ui/transcript.rs", "RETRY_DELIVERY")]).is_empty(),
        "an exception covers the method's constant and its name in that file"
    );
    assert_eq!(
        sites(&[]),
        [
            (
                "ui/transcript.rs".to_owned(),
                1,
                "methods::RETRY_DELIVERY".to_owned()
            ),
            (
                "ui/transcript.rs".to_owned(),
                1,
                "\"RetryDelivery\"".to_owned()
            ),
        ],
        "a call to an unserved method must be reported"
    );

    let surface = surface();
    let unserved: Vec<(String, String)> = surface
        .methods
        .iter()
        .filter(|m| !surface.dispatched.contains(&m.const_name))
        .map(|m| (m.const_name.clone(), m.name.clone()))
        .collect();
    let sources: Vec<(String, String)> = listed_files()
        .iter()
        .filter(|p| has_ext(p, &["rs"]))
        .map(|p| repo_rel(p))
        .filter(|rel| rel.starts_with("crates/ui/") || rel.starts_with("apps/"))
        .map(|rel| (rel.clone(), read(&rel)))
        .collect();
    assert!(
        sources.len() > 100,
        "the scanner must reach the UI sources ({} files)",
        sources.len()
    );
    // The transcript's "Not delivered — retry" affordance restarts the send's
    // grace clock and then calls `RetryDelivery`, which the engine answers
    // `UnknownMethod`: the click buys a second "Sending…" phase and nothing
    // else. A known product gap (docs/subsystems/shell-registry.md), kept
    // until delivery retry is served or the affordance is removed.
    const EXCEPTIONS: [(&str, &str); 1] = [("crates/ui/src/transcript/mod.rs", "RETRY_DELIVERY")];
    let problems: Vec<String> = unserved_call_sites(&sources, &unserved, &EXCEPTIONS)
        .iter()
        .map(|(file, line, what)| {
            format!("{file}:{line}: {what} is unserved (the engine answers UnknownMethod)")
        })
        .collect();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    let every = unserved_call_sites(&sources, &unserved, &[]);
    for (file, allowed_const) in EXCEPTIONS {
        let live = every
            .iter()
            .filter(|(f, _, _)| f == file)
            .filter(|(_, _, what)| {
                what.strip_prefix("methods::") == Some(allowed_const)
                    || unserved
                        .iter()
                        .any(|(c, name)| c == allowed_const && what == &format!("\"{name}\""))
            })
            .count();
        assert_eq!(
            live, 1,
            "{file}: the {allowed_const} exception no longer matches one call site — drop it from EXCEPTIONS"
        );
    }
}

/// (file, line) of every `holt_engine::` path in production UI code — a
/// comment line is prose, not an import.
fn engine_import_sites(sources: &[(String, String)]) -> Vec<(String, usize)> {
    sources
        .iter()
        .flat_map(|(path, source)| {
            source
                .match_indices("holt_engine::")
                .filter(|(i, _)| {
                    let line_start = source[..*i].rfind('\n').map_or(0, |n| n + 1);
                    !source[line_start..*i].trim_start().starts_with("//")
                })
                .map(move |(i, _)| (path.clone(), line_of(source, i)))
        })
        .collect()
}

#[test]
fn ui_reaches_the_engine_only_at_bootstrap() {
    let sources = [
        (
            "crates/ui/src/state.rs".to_owned(),
            "use holt_engine::{EngineConfig, LocalEngine};".to_owned(),
        ),
        (
            "crates/ui/src/panel.rs".to_owned(),
            "let e = holt_engine::LocalEngine::assemble(c);".to_owned(),
        ),
    ];
    assert_eq!(
        engine_import_sites(&sources[..1]),
        [("crates/ui/src/state.rs".to_owned(), 1)],
        "the bootstrap import is the one allowed site"
    );
    assert_eq!(
        engine_import_sites(&sources).len(),
        2,
        "any other engine path must be reported"
    );
    let mid_file = "use holt_engine::{EngineConfig, LocalEngine};\n#[cfg(test)]\nmod tests;\npub fn run_app() { let _ = holt_engine::LocalEngine::assemble(c); }\n";
    assert_eq!(
        engine_import_sites(&[("crates/ui/src/lib.rs".to_owned(), production_part(mid_file))])
            .len(),
        2,
        "a test-only module declared mid-file must not hide the production code under it"
    );

    let sources: Vec<(String, String)> = listed_files()
        .iter()
        .filter(|p| has_ext(p, &["rs"]))
        .map(|p| repo_rel(p))
        .filter(|rel| rel.starts_with("crates/ui/") && !is_test_file(rel))
        .map(|rel| {
            let part = production_part(&read(&rel));
            (rel, part)
        })
        .collect();
    assert!(
        sources.len() > 50,
        "the scanner must reach the UI sources ({} files)",
        sources.len()
    );
    let problems: Vec<String> = engine_import_sites(&sources)
        .into_iter()
        .filter(|(file, _)| file != "crates/ui/src/state.rs")
        .map(|(file, line)| format!("{file}:{line}: `crates/ui` names `holt_engine` outside the bootstrap import in ui/state.rs — talk to the engine through `rpc::methods`"))
        .collect();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    let bootstrap = read("crates/ui/src/state.rs");
    assert!(
        bootstrap.contains("use holt_engine::{EngineConfig, LocalEngine};"),
        "ui/state.rs's bootstrap import changed: update this test and ARCHITECTURE.md's topology paragraph together"
    );
}

fn backticked_tokens(cell: &str) -> Vec<String> {
    backticked(cell)
        .into_iter()
        .map(|(_, token)| token)
        .collect()
}

/// Rows of the RPC-surface table in `ARCHITECTURE.md`: (family, methods, pages).
fn rpc_table_rows(architecture: &str) -> Vec<[String; 3]> {
    let start = architecture
        .find("## The RPC surface")
        .expect("## The RPC surface");
    let rest = &architecture[start..];
    let section = &rest[..rest.find("\n## ").unwrap_or(rest.len())];
    section
        .lines()
        .filter(|l| l.starts_with('|') && !l.contains("---"))
        .skip(1)
        .filter_map(|l| {
            let cells: Vec<String> = l
                .trim()
                .trim_matches('|')
                .split('|')
                .map(|c| c.trim().to_owned())
                .collect();
            cells.try_into().ok()
        })
        .collect()
}

fn table_problems(
    rows: &[[String; 3]],
    method_names: &BTreeSet<String>,
    served: &BTreeSet<String>,
    op_exists: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    for [family, methods, _] in rows {
        for token in backticked_tokens(methods) {
            if let Some(op) = token.strip_prefix("Mutate ") {
                if !op_exists(op) {
                    problems.push(format!(
                        "{family}: `Mutate {op}` is not an op the engine dispatches"
                    ));
                }
            } else if !method_names.contains(&token) {
                problems.push(format!(
                    "{family}: `{token}` is not a method in rpc::methods"
                ));
            } else if !served.contains(&token) {
                problems.push(format!("{family}: `{token}` is not served by the engine"));
            }
        }
    }
    problems
}

#[test]
fn rpc_table_names_are_real_methods() {
    let table = "## The RPC surface\n\n| Family | Selected methods | Owning page |\n| --- | --- | --- |\n| A | `EngineInfo`, `Mutate createChat` | [x](docs/subsystems/x.md) |\n| B | `Nope`, `AddRepo`, `Mutate ghost` | [y](docs/subsystems/y.md) |\n\n## Boot path\n| after | the | section |\n";
    let rows = rpc_table_rows(table);
    assert_eq!(
        rows.len(),
        2,
        "header, separator, and later sections are not rows"
    );
    assert_eq!(rows[0][2], "[x](docs/subsystems/x.md)");

    let method_names = BTreeSet::from(["EngineInfo".to_owned(), "AddRepo".to_owned()]);
    let served = BTreeSet::from(["EngineInfo".to_owned()]);
    let ops = |op: &str| op == "createChat";
    assert!(
        table_problems(&rows[..1], &method_names, &served, &ops).is_empty(),
        "a served method and a dispatched Mutate op pass"
    );
    assert_eq!(
        table_problems(&rows, &method_names, &served, &ops),
        [
            "B: `Nope` is not a method in rpc::methods",
            "B: `AddRepo` is not served by the engine",
            "B: `Mutate ghost` is not an op the engine dispatches",
        ],
        "an unknown method, an unserved one, and an unknown op must be reported"
    );

    let surface = surface();
    let method_names: BTreeSet<String> = surface.methods.iter().map(|m| m.name.clone()).collect();
    let served = surface.served();
    let dispatch = read("crates/engine/src/rpc.rs") + &read("crates/engine/src/rpc/spaces.rs");
    let ops = |op: &str| dispatch.contains(&format!("\"{op}\""));
    let rows = rpc_table_rows(&read("ARCHITECTURE.md"));
    assert!(
        rows.len() >= 10,
        "the scanner must reach the table ({} rows)",
        rows.len()
    );
    let problems = table_problems(&rows, &method_names, &served, &ops);
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

/// (file, line) of citations of a path under `docs/research/` or
/// `docs/tasks/` — directories `.gitignore` keeps out of the repository.
fn scratch_doc_citations(text: &str) -> Vec<(usize, String)> {
    ["docs/research/", "docs/tasks/"]
        .iter()
        .flat_map(|prefix| text.match_indices(*prefix).map(move |(i, _)| (i, *prefix)))
        .map(|(i, prefix)| {
            let path: String = text[i + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "_./-".contains(*c))
                .collect();
            (line_of(text, i), format!("{prefix}{path}"))
        })
        .collect()
}

#[test]
fn live_docs_cite_no_scratch_document() {
    let cited = "see docs/research/notes.md and docs/tasks/x/plan.md, not docs/README.md";
    assert_eq!(
        scratch_doc_citations(cited)
            .into_iter()
            .map(|(_, p)| p)
            .collect::<Vec<_>>(),
        ["docs/research/notes.md", "docs/tasks/x/plan.md"],
        "a citation of a gitignored document must be reported"
    );
    assert!(scratch_doc_citations("see docs/subsystems/README.md").is_empty());

    let tracked: BTreeSet<String> = tracked_files().iter().map(|p| repo_rel(p)).collect();
    let mut problems = Vec::new();
    let mut scanned = 0;
    for path in listed_files().iter().filter(|p| has_ext(p, &["md"])) {
        let rel = repo_rel(path);
        // The logs record what was true when it was true.
        if matches!(rel.as_str(), "docs/RETROS.md" | "docs/DECISION.md") {
            continue;
        }
        scanned += 1;
        let text = std::fs::read_to_string(path).unwrap_or_default();
        for (line, cited) in scratch_doc_citations(&text) {
            if !tracked.contains(&cited) {
                problems.push(format!("{rel}:{line}: `{cited}` is not in the repository (docs/research/ and docs/tasks/ are gitignored) — state the fact here or link a tracked document"));
            }
        }
    }
    assert!(
        scanned >= 30,
        "the scanner must reach the documents ({scanned} .md files)"
    );
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

fn page_corpus() -> String {
    pages()
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Served methods a reader cannot find: named in no subsystem page, and
/// sitting in a block of constants with no doc comment at all.
fn undiscoverable(methods: &[Method], served: &BTreeSet<String>, pages: &str) -> Vec<String> {
    methods
        .iter()
        .filter(|m| served.contains(&m.name) && !contains_word(pages, &m.name) && !m.documented)
        .map(|m| m.name.clone())
        .collect()
}

#[test]
fn every_served_method_is_discoverable() {
    let method = |name: &str, documented| Method {
        const_name: name.to_uppercase(),
        name: name.to_owned(),
        documented,
    };
    let methods = [
        method("InPage", false),
        method("Documented", true),
        method("Nowhere", false),
    ];
    let served = BTreeSet::from([
        "InPage".to_owned(),
        "Documented".to_owned(),
        "Nowhere".to_owned(),
    ]);
    assert_eq!(
        undiscoverable(&methods, &served, "the InPage method"),
        ["Nowhere"],
        "a method with neither a page nor a doc comment must be reported"
    );

    let surface = surface();
    let served = surface.served();
    // This proves a reader can find each method — from its page or next to
    // its constant. It says nothing about whether the description is right.
    let mut problems: Vec<String> = undiscoverable(&surface.methods, &served, &surface.pages)
        .iter()
        .map(|name| format!("`{name}` is named in no docs/subsystems page and its constant block in crates/rpc/src/lib.rs has no doc comment"))
        .collect();
    // ARCHITECTURE.md's table promises each family's behavior lives in the
    // row's owning pages.
    let by_name: BTreeMap<&str, &Method> = surface
        .methods
        .iter()
        .map(|m| (m.name.as_str(), m))
        .collect();
    for [family, listed, owning] in rpc_table_rows(&read("ARCHITECTURE.md")) {
        let stems: Vec<&str> = owning
            .split("](")
            .filter_map(|after| after.strip_prefix("docs/subsystems/"))
            .filter_map(|rest| rest.split(".md)").next())
            .collect();
        let text: String = stems
            .iter()
            .map(|stem| read(&format!("docs/subsystems/{stem}.md")))
            .collect();
        for token in backticked_tokens(&listed) {
            let name = token.strip_prefix("Mutate ").unwrap_or(&token);
            let const_name = by_name.get(name).map(|m| m.const_name.as_str());
            let named = contains_word(&text, name)
                || const_name.is_some_and(|c| {
                    contains_word(&text, c) || contains_word(&text, &format!("methods::{c}"))
                });
            if !named {
                problems.push(format!(
                    "ARCHITECTURE.md RPC table, {family}: `{token}` is named in none of the row's pages ({})",
                    stems.join(", ")
                ));
            }
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn relative_links_resolve() {
    let text = "see [a](a.md), [b](b.md#frag), ![c](c.png), [web](https://x.y/z), [self](#top), and `[lit](gone.md)`\n\n```\n[code](gone.md)\n```\nthen [gone](gone.md)\n";
    let known = |p: &str| matches!(p, "a.md" | "b.md" | "c.png");
    let broken = broken_links(text, &known);
    assert_eq!(
        broken
            .iter()
            .map(|l| (l.line, l.target.as_str()))
            .collect::<Vec<_>>(),
        [(6, "gone.md")],
        "only the real relative link to a missing file is reported, at its line"
    );
    assert!(
        broken_links("see [a](a.md)", &known).is_empty(),
        "a link to an existing file passes"
    );

    let mut broken = Vec::new();
    let root = repo_root();
    let (mut files, mut links) = (0, 0);
    for path in listed_files().iter().filter(|p| has_ext(p, &["md"])) {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        files += 1;
        let base = path.parent().unwrap_or(root);
        let exists = |rel: &str| base.join(rel).exists();
        links += markdown_links(&without_code(&text))
            .iter()
            .filter(|l| link_path(&l.target).is_some())
            .count();
        for link in broken_links(&text, &exists) {
            broken.push(format!(
                "{}:{} -> {}",
                repo_rel(path),
                link.line,
                link.target
            ));
        }
    }
    assert!(
        files >= 30 && links >= 200,
        "the scanner must reach the links ({files} files, {links} relative links)"
    );
    assert!(broken.is_empty(), "\n{}", broken.join("\n"));
}
