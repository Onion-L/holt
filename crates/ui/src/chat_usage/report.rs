//! The context report: `build_report` turns the snapshot — the latest
//! request's model-facing Context — into the rows, groups and garden stones
//! the right-pane tab renders, and `ReportModel` answers the panel's queries
//! (target lookup, a stone's rows, the narrow/wide scroll index). Headline
//! numbers stay the engine's; the one re-derivation is the rule rows'
//! shares, re-estimated from the System Prompt text the frame reports whole.
//! The stone palette (`KansoPalette`) stays in the parent, so this file
//! never touches drawing code.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtractedRule {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) estimated_tokens: u64,
    pub(crate) is_user_rule: bool,
}

/// A rule is user-level when it is NOT on the project walk: every project
/// `AGENTS.md` sits on the ancestor chain of the chat's cwd, and personal
/// rules (`~/.claude/…`) do not. Both inputs are engine-side strings (the
/// walked rule paths and the chat's folder), so a remote engine's paths
/// classify correctly — the env-var sniff this replaces judged the UI
/// machine's `HOME` instead.
fn is_user_rule_path(path: &str, cwd: Option<&str>) -> bool {
    let Some(cwd) = cwd else {
        // No folder to walk against: keep the project grouping, matching
        // the walk-less chat the engine itself runs.
        return false;
    };
    let Some(rule_dir) = std::path::Path::new(path).parent() else {
        return true;
    };
    let mut dir = Some(std::path::Path::new(cwd));
    while let Some(current) = dir {
        if current == rule_dir {
            return false;
        }
        dir = current.parent();
    }
    true
}

#[derive(Clone, Debug)]
pub(super) struct GardenStone {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) short: String,
    pub(super) tokens: u64,
    pub(super) fill: Hsla,
    pub(super) rim: Hsla,
    pub(super) dot: Hsla,
    pub(super) glyph: StoneGlyph,
    pub(super) hint: String,
    pub(super) is_free: bool,
    pub(super) visual_weight: f32,
}

#[derive(Clone, Debug)]
pub(super) struct ReportItem {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) badge: Option<(String, bool)>,
    pub(super) estimated_tokens: u64,
    pub(super) content: String,
    /// Nested rows shown when the item expands (a turn's messages). Leaves
    /// keep this empty and show `content` instead.
    pub(super) children: Vec<ReportItem>,
}

#[derive(Clone, Debug)]
pub(super) struct ReportRow {
    pub(super) id: String,
    pub(super) stone_id: String,
    pub(super) icon: &'static str,
    pub(super) color: Hsla,
    pub(super) title: String,
    pub(super) sub: Option<String>,
    pub(super) estimated_tokens: u64,
    /// Verbatim body shown when the row is open (e.g. System prompt). Empty
    /// for rows whose detail lives in `children`.
    pub(super) content: String,
    pub(super) content_selector: Option<String>,
    pub(super) children: Vec<ReportItem>,
}

#[derive(Clone, Debug)]
pub(super) struct ReportGroup {
    pub(super) id: &'static str,
    pub(super) title: String,
    pub(super) total_tokens: u64,
    pub(super) rows: Vec<ReportRow>,
}

pub(super) struct ReportModel {
    pub(super) stones: Vec<GardenStone>,
    pub(super) groups: Vec<ReportGroup>,
    pub(super) entries_total: u64,
    pub(super) free_tokens: Option<u64>,
    pub(super) model_label: String,
    pub(super) request_badge: String,
    pub(super) loading_mcp_servers: Vec<String>,
}

impl ReportModel {
    pub(super) fn row_by_id(&self, id: &str) -> Option<&ReportRow> {
        self.groups
            .iter()
            .flat_map(|group| group.rows.iter())
            .find(|row| row.id == id)
    }

    pub(super) fn rows_for_stone<'a>(
        &'a self,
        stone_id: &'a str,
    ) -> impl Iterator<Item = &'a ReportRow> + 'a {
        self.groups
            .iter()
            .flat_map(|group| group.rows.iter())
            .filter(move |row| row.stone_id == stone_id)
    }

    pub(super) fn stone_by_id(&self, stone_id: &str) -> Option<&GardenStone> {
        self.stones.iter().find(|stone| stone.id == stone_id)
    }

    pub(super) fn has_target(&self, target: &str) -> bool {
        if target == "conversation" {
            return self.groups.iter().any(|group| group.id == "session");
        }
        self.row_by_id(target).is_some()
    }

    pub(super) fn has_expandable_id(&self, id: &str) -> bool {
        fn item_contains(item: &ReportItem, id: &str) -> bool {
            item.id == id || item.children.iter().any(|child| item_contains(child, id))
        }
        self.groups
            .iter()
            .flat_map(|group| group.rows.iter())
            .any(|row| row.id == id || row.children.iter().any(|item| item_contains(item, id)))
    }

    /// Child index of the target inside the right-side (or full narrow) scroll
    /// container, where narrow mode prepends `summary` and `garden` before the
    /// group headers and rows.
    pub(super) fn scroll_index_for(&self, target: &str, wide: bool) -> Option<usize> {
        let mut index = if wide { 0usize } else { 2usize };
        for group in &self.groups {
            if target == "conversation" && group.id == "session" {
                return Some(index);
            }
            index += 1; // group header
            for row in &group.rows {
                if row.id == target {
                    return Some(index);
                }
                index += 1;
            }
        }
        None
    }
}

pub(super) fn stone_for_section(target: &str, row_stone: &str) -> String {
    match target {
        "tools" => "tools".into(),
        section if section.starts_with("mcp-") => "mcp".into(),
        "system" | "rules" | "skills" => "sys_rules".into(),
        _ => row_stone.to_string(),
    }
}

fn is_shell_tool_name(name: Option<&str>) -> bool {
    matches!(
        name,
        Some("bash" | "run_command" | "background_output" | "background_status")
    )
}

impl ContextUsagePanel {
    fn entry_title(entry: &holt_proto::ChatContextEntry) -> String {
        use holt_proto::ChatContextEntryKind as Kind;
        let index = entry
            .id
            .strip_prefix("message-")
            .and_then(|index| index.parse::<usize>().ok())
            .map_or(0, |index| index + 1);
        match entry.kind {
            Kind::SystemPrompt => t!("conversation_transcript.usage.report.system_prompt").into(),
            Kind::ToolDefinitions => t!(
                "conversation_transcript.usage.report.tool_definitions",
                count = entry.children.len()
            )
            .into(),
            Kind::Tool => entry.name.clone().unwrap_or_default(),
            Kind::McpServer => match entry.name.as_deref() {
                Some(server) => t!(
                    "conversation_transcript.usage.report.mcp_server",
                    server = server
                )
                .into_owned(),
                None => t!("conversation_transcript.usage.category.mcp").into_owned(),
            },
            Kind::Skill => entry.name.clone().unwrap_or_default(),
            Kind::Skills => t!(
                "conversation_transcript.usage.report.skills",
                count = entry.children.len()
            )
            .into(),
            Kind::ProjectInstructions => entry
                .name
                .as_deref()
                .map(|path| {
                    path.split('/')
                        .next_back()
                        .unwrap_or("AGENTS.md")
                        .to_string()
                })
                .unwrap_or_else(|| {
                    t!("conversation_transcript.usage.report.project_instructions").into_owned()
                }),
            Kind::UserMessage => {
                t!("conversation_transcript.usage.report.user", index = index).into()
            }
            Kind::AssistantMessage => t!(
                "conversation_transcript.usage.report.assistant",
                index = index
            )
            .into(),
            Kind::ToolResult => {
                let label = t!(
                    "conversation_transcript.usage.report.tool_result",
                    index = index
                );
                entry.name.as_ref().map_or_else(
                    || label.clone().into_owned(),
                    |name| format!("{label} · {name}"),
                )
            }
            // A newer engine's entry kind: name it when the entry carries
            // one, otherwise fall back to the generic label — the row and its
            // tokens stay visible either way.
            Kind::Unknown => entry.name.clone().unwrap_or_else(|| {
                t!("conversation_transcript.usage.report.unknown_entry").into_owned()
            }),
        }
    }

    fn request_badge(snapshot: &holt_proto::ChatContextSnapshot) -> String {
        if snapshot.preview {
            t!("conversation_transcript.usage.report.next_badge").into_owned()
        } else {
            t!("conversation_transcript.usage.report.latest_badge").into_owned()
        }
    }

    pub(super) fn build_report(
        snapshot: &holt_proto::ChatContextSnapshot,
        occupancy: &Occupancy,
        palette: &KansoPalette,
    ) -> ReportModel {
        use holt_proto::ChatContextEntryKind as Kind;

        let mut system_row: Option<ReportRow> = None;
        let mut tools_row: Option<ReportRow> = None;
        let mut skills_row: Option<ReportRow> = None;
        let mut mcp_rows: Vec<ReportRow> = Vec::new();
        let mut extracted_rules: Vec<ExtractedRule> = Vec::new();

        let mut shell_items: Vec<ReportItem> = Vec::new();
        let mut file_items: Vec<ReportItem> = Vec::new();
        let mut dialogue_messages: Vec<(bool, ReportItem)> = Vec::new();
        let mut tally = StoneTally::default();

        for entry in &snapshot.entries {
            match entry.kind {
                Kind::SystemPrompt => system_row = Some(Self::system_prompt_row(entry, palette)),
                Kind::ProjectInstructions => {
                    let path = entry.name.clone().unwrap_or_default();
                    let is_user = is_user_rule_path(&path, snapshot.cwd.as_deref());
                    extracted_rules.push(ExtractedRule {
                        is_user_rule: is_user,
                        path,
                        content: entry.content.clone(),
                        estimated_tokens: entry.estimated_tokens,
                    });
                }
                Kind::ToolDefinitions => {
                    tools_row = Some(Self::tool_definitions_row(entry, palette));
                }
                Kind::Skills => {
                    tally.skill_count = entry.children.len();
                    skills_row = Some(Self::skills_row(entry, palette));
                }
                Kind::McpServer => {
                    let (row, loaded_count, has_loading_state) =
                        Self::mcp_server_row(entry, palette);
                    tally.mcp_tools += entry.children.len();
                    tally.mcp_servers += 1;
                    tally.mcp_loaded_tools += loaded_count;
                    tally.mcp_loading_state |= has_loading_state;
                    if tally.mcp_servers == 1 {
                        tally.single_mcp_title = Some(row.title.clone());
                    }
                    mcp_rows.push(row);
                }
                Kind::ToolResult => {
                    let item = ReportItem {
                        id: entry.id.clone(),
                        title: Self::entry_title(entry),
                        badge: entry.name.clone().map(|n| (n, false)),
                        estimated_tokens: entry.estimated_tokens,
                        content: entry.content.clone(),
                        children: Vec::new(),
                    };
                    if is_shell_tool_name(entry.name.as_deref()) {
                        shell_items.push(item);
                    } else {
                        file_items.push(item);
                    }
                }
                Kind::UserMessage | Kind::AssistantMessage | Kind::Unknown => {
                    dialogue_messages.push((
                        entry.kind == Kind::UserMessage,
                        ReportItem {
                            id: entry.id.clone(),
                            title: Self::entry_title(entry),
                            badge: None,
                            estimated_tokens: entry.estimated_tokens,
                            content: entry.content.clone(),
                            children: Vec::new(),
                        },
                    ));
                }
                Kind::Tool | Kind::Skill => {}
            }
        }

        // Build Rules row if any ProjectInstructions arrived.
        tally.rule_files = extracted_rules.len();
        let rules_row = Self::rules_row(extracted_rules, palette);

        // Build Session rows (Shell, Files & Tools, Dialogue).
        tally.shell_tokens = shell_items.iter().map(|i| i.estimated_tokens).sum();
        let shell_row = Self::shell_row(shell_items, tally.shell_tokens, palette);
        tally.file_tokens = file_items.iter().map(|i| i.estimated_tokens).sum();
        let files_row = Self::files_row(file_items, tally.file_tokens, palette);
        let dialogue_row = Self::dialogue_row(dialogue_messages, palette);
        tally.dialogue_tokens = dialogue_row.as_ref().map_or(0, |row| row.estimated_tokens);
        let mut session_rows: Vec<ReportRow> = [shell_row, files_row, dialogue_row]
            .into_iter()
            .flatten()
            .collect();
        session_rows.sort_by_key(|a| std::cmp::Reverse(a.estimated_tokens));

        // Build Setup & rules rows, sorted descending by tokens.
        let mut setup_rows: Vec<ReportRow> = Vec::new();
        if let Some(row) = tools_row {
            setup_rows.push(row);
        }
        setup_rows.extend(mcp_rows);
        if let Some(row) = system_row {
            setup_rows.push(row);
        }
        if let Some(row) = rules_row {
            setup_rows.push(row);
        }
        if let Some(row) = skills_row {
            setup_rows.push(row);
        }
        setup_rows.sort_by(|a, b| {
            b.estimated_tokens
                .cmp(&a.estimated_tokens)
                .then_with(|| a.title.cmp(&b.title))
        });

        let session_total: u64 = session_rows.iter().map(|r| r.estimated_tokens).sum();
        let setup_total: u64 = setup_rows.iter().map(|r| r.estimated_tokens).sum();
        let entries_total = session_total + setup_total;

        let mut groups = Vec::new();
        if !session_rows.is_empty() {
            groups.push(ReportGroup {
                id: "session",
                title: t!("conversation_transcript.usage.report.group_session").into_owned(),
                total_tokens: session_total,
                rows: session_rows,
            });
        }
        if !setup_rows.is_empty() {
            groups.push(ReportGroup {
                id: "setup",
                title: t!("conversation_transcript.usage.report.group_setup").into_owned(),
                total_tokens: setup_total,
                rows: setup_rows,
            });
        }

        let mut stones = garden_stones(&groups, &tally, palette);
        let free_tokens = free_tokens(occupancy, entries_total);
        if let Some(stone) = free_stone(&stones, free_tokens, occupancy.window, palette) {
            stones.push(stone);
        }

        let model_label = if snapshot.model.is_empty() {
            "—".to_string()
        } else {
            snapshot.model.clone()
        };
        ReportModel {
            stones,
            groups,
            entries_total,
            free_tokens,
            model_label,
            request_badge: Self::request_badge(snapshot),
            loading_mcp_servers: snapshot.loading_mcp_servers.clone(),
        }
    }

    /// The System Prompt row: the frame reports it whole, so the row shows
    /// its text verbatim.
    fn system_prompt_row(
        entry: &holt_proto::ChatContextEntry,
        palette: &KansoPalette,
    ) -> ReportRow {
        ReportRow {
            id: entry.id.clone(),
            stone_id: "sys_rules".into(),
            icon: crate::icons::TUNING,
            color: palette.sys_rules_dot,
            title: t!("conversation_transcript.usage.report.system_prompt").into_owned(),
            sub: None,
            estimated_tokens: entry.estimated_tokens,
            content: entry.content.clone(),
            content_selector: Some(format!("context-content-{}", entry.id)),
            children: Vec::new(),
        }
    }

    /// The Tool Definitions row: its children are the tools sorted by tokens
    /// (descending) then title — the order every child list keeps.
    fn tool_definitions_row(
        entry: &holt_proto::ChatContextEntry,
        palette: &KansoPalette,
    ) -> ReportRow {
        let mut children: Vec<ReportItem> = entry
            .children
            .iter()
            .map(|tool| ReportItem {
                id: tool.id.clone(),
                title: Self::entry_title(tool),
                badge: None,
                estimated_tokens: tool.estimated_tokens,
                content: Self::format_tool_content(&tool.content),
                children: Vec::new(),
            })
            .collect();
        children.sort_by(|a, b| {
            b.estimated_tokens
                .cmp(&a.estimated_tokens)
                .then_with(|| a.title.cmp(&b.title))
        });
        ReportRow {
            id: entry.id.clone(),
            stone_id: "tools".into(),
            icon: crate::icons::WRENCH,
            color: palette.tools_dot,
            title: t!("conversation_transcript.usage.report.tool_definitions_label").into_owned(),
            sub: Some(
                if entry.children.len() == 1 {
                    t!(
                        "conversation_transcript.usage.report.tools_count.one",
                        count = entry.children.len()
                    )
                } else {
                    t!(
                        "conversation_transcript.usage.report.tools_count.other",
                        count = entry.children.len()
                    )
                }
                .into_owned(),
            ),
            estimated_tokens: entry.estimated_tokens,
            content: String::new(),
            content_selector: None,
            children,
        }
    }

    /// The Skills row, its children sorted like the tool list.
    fn skills_row(entry: &holt_proto::ChatContextEntry, palette: &KansoPalette) -> ReportRow {
        let skill_count = entry.children.len();
        let mut children: Vec<ReportItem> = entry
            .children
            .iter()
            .map(|skill| ReportItem {
                id: skill.id.clone(),
                title: Self::entry_title(skill),
                badge: None,
                estimated_tokens: skill.estimated_tokens,
                content: skill.content.clone(),
                children: Vec::new(),
            })
            .collect();
        children.sort_by(|a, b| {
            b.estimated_tokens
                .cmp(&a.estimated_tokens)
                .then_with(|| a.title.cmp(&b.title))
        });
        ReportRow {
            id: entry.id.clone(),
            stone_id: "sys_rules".into(),
            icon: crate::icons::CUBE,
            color: palette.skills_dot,
            title: t!("conversation_transcript.usage.report.skills_label").into_owned(),
            sub: Some(
                if skill_count == 1 {
                    t!(
                        "conversation_transcript.usage.report.skills_count.one",
                        count = skill_count
                    )
                } else {
                    t!(
                        "conversation_transcript.usage.report.skills_count.other",
                        count = skill_count
                    )
                }
                .into_owned(),
            ),
            estimated_tokens: entry.estimated_tokens,
            content: String::new(),
            content_selector: None,
            children,
        }
    }

    /// One MCP server's row. A tool's title drops the server's `mcp__<server>__`
    /// prefix; a Loaded or Deferred tool carries its state as a badge and
    /// counts into the row's loaded ratio, while an unknown state adds no
    /// badge. Also returns how many tools are Loaded and whether any carried
    /// a state at all — the MCP stone's hint sums these across servers.
    fn mcp_server_row(
        entry: &holt_proto::ChatContextEntry,
        palette: &KansoPalette,
    ) -> (ReportRow, usize, bool) {
        let server_prefix = entry.name.as_ref().map(|server| format!("mcp__{server}__"));
        let mut loaded_count = 0usize;
        let mut has_loading_state = false;
        let mut children: Vec<ReportItem> = entry
            .children
            .iter()
            .map(|tool| {
                let raw_title = Self::entry_title(tool);
                let clean_title = server_prefix
                    .as_deref()
                    .and_then(|prefix| raw_title.strip_prefix(prefix))
                    .unwrap_or(&raw_title)
                    .to_string();
                let badge = match tool.tool_loading_state {
                    Some(holt_proto::ToolLoadingState::Loaded) => {
                        has_loading_state = true;
                        loaded_count += 1;
                        Some((
                            t!("conversation_transcript.usage.report.tool_loaded").into_owned(),
                            true,
                        ))
                    }
                    Some(holt_proto::ToolLoadingState::Deferred) => {
                        has_loading_state = true;
                        Some((
                            t!("conversation_transcript.usage.report.tool_deferred").into_owned(),
                            false,
                        ))
                    }
                    _ => None,
                };
                ReportItem {
                    id: tool.id.clone(),
                    title: clean_title,
                    badge,
                    estimated_tokens: tool.estimated_tokens,
                    content: Self::format_tool_content(&tool.content),
                    children: Vec::new(),
                }
            })
            .collect();
        children.sort_by(|a, b| {
            b.estimated_tokens
                .cmp(&a.estimated_tokens)
                .then_with(|| a.title.cmp(&b.title))
        });
        let total = entry.children.len();
        let title = Self::entry_title(entry);
        let sub = if has_loading_state {
            t!(
                "conversation_transcript.usage.report.mcp_loaded_ratio",
                loaded = loaded_count,
                total = total
            )
            .into_owned()
        } else if total == 1 {
            t!(
                "conversation_transcript.usage.report.mcp_tools_count.one",
                count = total
            )
            .into_owned()
        } else {
            t!(
                "conversation_transcript.usage.report.mcp_tools_count.other",
                count = total
            )
            .into_owned()
        };
        let row = ReportRow {
            id: entry.id.clone(),
            stone_id: "mcp".into(),
            icon: crate::icons::WIDGET,
            color: palette.mcp_dot,
            title,
            sub: Some(sub),
            estimated_tokens: entry.estimated_tokens,
            content: String::new(),
            content_selector: None,
            children,
        };
        (row, loaded_count, has_loading_state)
    }

    /// The Rules row from the ProjectInstructions entries: one child for the
    /// project's rule files and one for the user's, each joining its files,
    /// with a count badge when it holds more than one. `None` without rules.
    fn rules_row(extracted_rules: Vec<ExtractedRule>, palette: &KansoPalette) -> Option<ReportRow> {
        let total_rule_files = extracted_rules.len();
        if extracted_rules.is_empty() {
            return None;
        }
        let rules_tokens: u64 = extracted_rules
            .iter()
            .map(|rule| rule.estimated_tokens)
            .sum();
        let (user_rules, project_rules): (Vec<_>, Vec<_>) =
            extracted_rules.into_iter().partition(|r| r.is_user_rule);
        let mut children = Vec::new();
        if !project_rules.is_empty() {
            let tokens = project_rules.iter().map(|r| r.estimated_tokens).sum();
            let content = project_rules
                .iter()
                .map(|r| format!("# {}\n{}", r.path, r.content))
                .collect::<Vec<_>>()
                .join("\n\n");
            children.push(ReportItem {
                id: "rule-project".into(),
                title: t!("conversation_transcript.usage.report.project_rules").into_owned(),
                badge: (project_rules.len() > 1).then(|| (project_rules.len().to_string(), false)),
                estimated_tokens: tokens,
                content,
                children: Vec::new(),
            });
        }
        if !user_rules.is_empty() {
            let tokens = user_rules.iter().map(|r| r.estimated_tokens).sum();
            let content = user_rules
                .iter()
                .map(|r| format!("# {}\n{}", r.path, r.content))
                .collect::<Vec<_>>()
                .join("\n\n");
            children.push(ReportItem {
                id: "rule-user".into(),
                title: t!("conversation_transcript.usage.report.user_rules").into_owned(),
                badge: (user_rules.len() > 1).then(|| (user_rules.len().to_string(), false)),
                estimated_tokens: tokens,
                content,
                children: Vec::new(),
            });
        }
        Some(ReportRow {
            id: "rules".into(),
            stone_id: "sys_rules".into(),
            icon: crate::icons::FOLDER,
            color: palette.rules_dot,
            title: t!("conversation_transcript.usage.report.rules_label").into_owned(),
            sub: Some(
                if total_rule_files == 1 {
                    t!(
                        "conversation_transcript.usage.report.files_count.one",
                        count = total_rule_files
                    )
                } else {
                    t!(
                        "conversation_transcript.usage.report.files_count.other",
                        count = total_rule_files
                    )
                }
                .into_owned(),
            ),
            estimated_tokens: rules_tokens,
            content: String::new(),
            content_selector: None,
            children,
        })
    }

    /// The Shell row: the shell tools' outputs, largest first.
    fn shell_row(items: Vec<ReportItem>, tokens: u64, palette: &KansoPalette) -> Option<ReportRow> {
        if items.is_empty() {
            return None;
        }
        let count = items.len();
        let mut items = items;
        items.sort_by_key(|a| std::cmp::Reverse(a.estimated_tokens));
        Some(ReportRow {
            id: "shell".into(),
            stone_id: "shell".into(),
            icon: crate::icons::TERMINAL,
            color: palette.shell_dot,
            title: t!("conversation_transcript.usage.report.session_shell").into_owned(),
            sub: Some(
                if count == 1 {
                    t!(
                        "conversation_transcript.usage.report.outputs_count.one",
                        count = count
                    )
                } else {
                    t!(
                        "conversation_transcript.usage.report.outputs_count.other",
                        count = count
                    )
                }
                .into_owned(),
            ),
            estimated_tokens: tokens,
            content: String::new(),
            content_selector: None,
            children: items,
        })
    }

    /// The Files & Tools row: every other tool's results, largest first.
    fn files_row(items: Vec<ReportItem>, tokens: u64, palette: &KansoPalette) -> Option<ReportRow> {
        if items.is_empty() {
            return None;
        }
        let count = items.len();
        let mut items = items;
        items.sort_by_key(|a| std::cmp::Reverse(a.estimated_tokens));
        Some(ReportRow {
            id: "files".into(),
            stone_id: "files".into(),
            icon: crate::icons::DOCUMENT,
            color: palette.files_dot,
            title: t!("conversation_transcript.usage.report.session_files").into_owned(),
            sub: Some(
                if count == 1 {
                    t!(
                        "conversation_transcript.usage.report.results_count.one",
                        count = count
                    )
                } else {
                    t!(
                        "conversation_transcript.usage.report.results_count.other",
                        count = count
                    )
                }
                .into_owned(),
            ),
            estimated_tokens: tokens,
            content: String::new(),
            content_selector: None,
            children: items,
        })
    }

    /// The Dialogue row: the history's turns under one row, labelled by how
    /// many turns there are.
    fn dialogue_row(
        messages: Vec<(bool, ReportItem)>,
        palette: &KansoPalette,
    ) -> Option<ReportRow> {
        if messages.is_empty() {
            return None;
        }
        let (turns, turn_index) = Self::history_turns(messages);
        let tokens: u64 = turns.iter().map(|item| item.estimated_tokens).sum();
        let turn_count = turn_index.max(turns.len());
        let turn_sub = if turn_count == 1 {
            t!(
                "conversation_transcript.usage.report.turns_count.one",
                count = turn_count
            )
        } else {
            t!(
                "conversation_transcript.usage.report.turns_count.other",
                count = turn_count
            )
        }
        .into_owned();
        Some(ReportRow {
            id: "dialogue".into(),
            stone_id: "dialogue".into(),
            icon: crate::icons::CHAT_ROUND_LINE,
            color: palette.dialogue_dot,
            title: t!("conversation_transcript.usage.report.session_dialogue").into_owned(),
            sub: Some(turn_sub),
            estimated_tokens: tokens,
            content: String::new(),
            content_selector: None,
            children: turns,
        })
    }

    /// The dialogue grouped into turns: a user message opens a turn that
    /// collects every message after it, and anything before the first user
    /// message forms one group of its own. Returns the turn items and how
    /// many of them are turns — the leading group does not count.
    fn history_turns(messages: Vec<(bool, ReportItem)>) -> (Vec<ReportItem>, usize) {
        let mut turn_groups: Vec<(bool, Vec<ReportItem>)> = Vec::new();
        for (is_user, message) in messages {
            if is_user {
                turn_groups.push((true, vec![message]));
            } else {
                match turn_groups.last_mut() {
                    Some((true, group)) => group.push(message),
                    _ => match turn_groups.first_mut() {
                        Some((false, group)) => group.push(message),
                        _ => turn_groups.push((false, vec![message])),
                    },
                }
            }
        }
        let mut turns = Vec::new();
        let mut turn_index = 0usize;
        for (is_turn, group) in turn_groups {
            let tokens: u64 = group.iter().map(|item| item.estimated_tokens).sum();
            let count = group.len();
            let (title, id) = if is_turn {
                turn_index += 1;
                (
                    t!(
                        "conversation_transcript.usage.report.turn",
                        index = turn_index
                    )
                    .into_owned(),
                    format!("turn-{}", group[0].id),
                )
            } else {
                (
                    t!("conversation_transcript.usage.report.before_first_user_message")
                        .into_owned(),
                    format!("pre-{}", group[0].id),
                )
            };
            turns.push(ReportItem {
                id,
                title,
                badge: (count > 1).then(|| (count.to_string(), false)),
                estimated_tokens: tokens,
                content: String::new(),
                children: group,
            });
        }
        (turns, turn_index)
    }

    fn format_tool_content(content: &str) -> String {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
            return content.to_string();
        };
        let Some(description) = value
            .get("description")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
        else {
            return content.to_string();
        };
        if let Some(params) = value.get("parameters")
            && let Ok(pretty_params) = serde_json::to_string_pretty(params)
        {
            format!("{description}\n\n{pretty_params}")
        } else {
            description.to_string()
        }
    }
}

/// What reading the entries added up to beyond the rows themselves: the
/// session rows' token totals, and the MCP, rule-file and skill counts the
/// garden stones are titled from.
#[derive(Default)]
struct StoneTally {
    shell_tokens: u64,
    file_tokens: u64,
    dialogue_tokens: u64,
    /// Servers seen, tools Loaded and listed across them, whether any tool
    /// carried a loading state, and the lone server's title when there is one.
    mcp_servers: usize,
    mcp_loaded_tools: usize,
    mcp_tools: usize,
    mcp_loading_state: bool,
    single_mcp_title: Option<String>,
    rule_files: usize,
    skill_count: usize,
}

/// The weight a stone is drawn by — tokens raised to 0.76, a sub-linear
/// monotonic curve that keeps token order while small contributors stay
/// visible.
fn stone_weight(tokens: u64) -> f32 {
    (tokens as f32).powf(0.76)
}

/// The garden stones for the assembled rows — Shell, Files, Dialogue,
/// Tools, MCP and System & rules, in that order — one per non-zero
/// contributor. The Free stone and the rank glyphs are added after.
fn garden_stones(
    groups: &[ReportGroup],
    tally: &StoneTally,
    palette: &KansoPalette,
) -> Vec<GardenStone> {
    let mut stones = Vec::new();
    if tally.shell_tokens > 0 {
        let label = t!("conversation_transcript.usage.report.session_shell").into_owned();
        stones.push(GardenStone {
            id: "shell".into(),
            title: label.clone(),
            short: label,
            tokens: tally.shell_tokens,
            fill: palette.shell_fill,
            rim: palette.shell_rim,
            dot: palette.shell_dot,
            glyph: StoneGlyph::None,
            hint: t!("conversation_transcript.usage.report.shell_hint").into_owned(),
            is_free: false,
            visual_weight: stone_weight(tally.shell_tokens),
        });
    }
    if tally.file_tokens > 0 {
        let label = t!("conversation_transcript.usage.report.session_files").into_owned();
        stones.push(GardenStone {
            id: "files".into(),
            title: label.clone(),
            short: label,
            tokens: tally.file_tokens,
            fill: palette.files_fill,
            rim: palette.files_rim,
            dot: palette.files_dot,
            glyph: StoneGlyph::None,
            hint: t!("conversation_transcript.usage.report.files_hint").into_owned(),
            is_free: false,
            visual_weight: stone_weight(tally.file_tokens),
        });
    }
    if tally.dialogue_tokens > 0 {
        let label = t!("conversation_transcript.usage.report.session_dialogue").into_owned();
        stones.push(GardenStone {
            id: "dialogue".into(),
            title: label.clone(),
            short: label,
            tokens: tally.dialogue_tokens,
            fill: palette.dialogue_fill,
            rim: palette.dialogue_rim,
            dot: palette.dialogue_dot,
            glyph: StoneGlyph::None,
            hint: t!("conversation_transcript.usage.report.dialogue_hint").into_owned(),
            is_free: false,
            visual_weight: stone_weight(tally.dialogue_tokens),
        });
    }
    if let Some(tools) = groups
        .iter()
        .flat_map(|g| g.rows.iter())
        .find(|r| r.id == "tools")
        && tools.estimated_tokens > 0
    {
        let count = tools.children.len();
        let hint = if count == 1 {
            t!(
                "conversation_transcript.usage.report.tools_hint.one",
                count = count
            )
        } else {
            t!(
                "conversation_transcript.usage.report.tools_hint.other",
                count = count
            )
        }
        .into_owned();
        stones.push(GardenStone {
            id: "tools".into(),
            title: tools.title.clone(),
            short: t!("conversation_transcript.usage.report.tools_stone").into_owned(),
            tokens: tools.estimated_tokens,
            fill: palette.tools_fill,
            rim: palette.tools_rim,
            dot: palette.tools_dot,
            glyph: StoneGlyph::None,
            hint,
            is_free: false,
            visual_weight: stone_weight(tools.estimated_tokens),
        });
    }
    let mcp_tokens: u64 = groups
        .iter()
        .flat_map(|g| g.rows.iter())
        .filter(|r| r.stone_id == "mcp")
        .map(|r| r.estimated_tokens)
        .sum();
    if mcp_tokens > 0 {
        let mcp_title = if tally.mcp_servers > 1 {
            t!(
                "conversation_transcript.usage.report.mcp_servers_title.other",
                count = tally.mcp_servers
            )
            .into_owned()
        } else {
            tally
                .single_mcp_title
                .clone()
                .unwrap_or_else(|| t!("conversation_transcript.usage.category.mcp").into_owned())
        };
        let mcp_hint = if tally.mcp_loading_state {
            t!(
                "conversation_transcript.usage.report.mcp_loaded_ratio",
                loaded = tally.mcp_loaded_tools,
                total = tally.mcp_tools
            )
            .into_owned()
        } else if tally.mcp_tools == 1 {
            t!(
                "conversation_transcript.usage.report.mcp_tools_count.one",
                count = tally.mcp_tools
            )
            .into_owned()
        } else {
            t!(
                "conversation_transcript.usage.report.mcp_tools_count.other",
                count = tally.mcp_tools
            )
            .into_owned()
        };
        stones.push(GardenStone {
            id: "mcp".into(),
            title: mcp_title,
            short: t!("conversation_transcript.usage.category.mcp").into_owned(),
            tokens: mcp_tokens,
            fill: palette.mcp_fill,
            rim: palette.mcp_rim,
            dot: palette.mcp_dot,
            glyph: StoneGlyph::None,
            hint: mcp_hint,
            is_free: false,
            visual_weight: stone_weight(mcp_tokens),
        });
    }
    let sys_rules_rows: Vec<&ReportRow> = groups
        .iter()
        .flat_map(|g| g.rows.iter())
        .filter(|r| r.stone_id == "sys_rules")
        .collect();
    let sys_rules_tokens: u64 = sys_rules_rows.iter().map(|r| r.estimated_tokens).sum();
    if sys_rules_tokens > 0 {
        let mut parts: Vec<String> = Vec::new();
        if sys_rules_rows.iter().any(|r| r.id == "system") {
            parts.push(t!("conversation_transcript.usage.report.system_prompt").into_owned());
        }
        if tally.rule_files > 0 {
            parts.push(
                if tally.rule_files == 1 {
                    t!(
                        "conversation_transcript.usage.report.rules_count.one",
                        count = tally.rule_files
                    )
                } else {
                    t!(
                        "conversation_transcript.usage.report.rules_count.other",
                        count = tally.rule_files
                    )
                }
                .into_owned(),
            );
        }
        if tally.skill_count > 0 {
            parts.push(
                if tally.skill_count == 1 {
                    t!(
                        "conversation_transcript.usage.report.skills_count.one",
                        count = tally.skill_count
                    )
                } else {
                    t!(
                        "conversation_transcript.usage.report.skills_count.other",
                        count = tally.skill_count
                    )
                }
                .into_owned(),
            );
        }
        let sys_rules_hint = parts.join(" · ");
        stones.push(GardenStone {
            id: "sys_rules".into(),
            title: t!("conversation_transcript.usage.report.sys_rules_stone_full").into_owned(),
            short: t!("conversation_transcript.usage.report.sys_rules_stone").into_owned(),
            tokens: sys_rules_tokens,
            fill: palette.sys_rules_fill,
            rim: palette.sys_rules_rim,
            dot: palette.sys_rules_dot,
            glyph: StoneGlyph::None,
            hint: sys_rules_hint,
            is_free: false,
            visual_weight: stone_weight(sys_rules_tokens),
        });
    }
    rank_stone_glyphs(&mut stones);
    stones
}

/// Zen dots go to at most the top three stones by weight rank — Solid,
/// Half, Hollow — ties broken by id.
fn rank_stone_glyphs(stones: &mut [GardenStone]) {
    let mut ranked_indices: Vec<usize> = (0..stones.len()).collect();
    ranked_indices.sort_by(|&a, &b| {
        stones[b]
            .visual_weight
            .partial_cmp(&stones[a].visual_weight)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| stones[a].id.cmp(&stones[b].id))
    });
    for (rank, idx) in ranked_indices.into_iter().take(3).enumerate() {
        stones[idx].glyph = match rank {
            0 => StoneGlyph::Solid,
            1 => StoneGlyph::Half,
            _ => StoneGlyph::Hollow,
        };
    }
}

/// The window's free headroom: the window above the larger of the
/// occupancy and the rows' total.
fn free_tokens(occupancy: &Occupancy, entries_total: u64) -> Option<u64> {
    let used_for_window = occupancy.tokens.max(entries_total);
    occupancy
        .window
        .filter(|window| *window > used_for_window)
        .map(|window| window - used_for_window)
}

/// The Free stone. Its drawn share is the true free ratio damped into
/// 6–17% of the drawing, so headroom never crowds out the contributors.
fn free_stone(
    stones: &[GardenStone],
    free: Option<u64>,
    window: Option<u64>,
    palette: &KansoPalette,
) -> Option<GardenStone> {
    let free = free?;
    let window = window.filter(|window| *window > 0)?;
    if stones.is_empty() {
        return None;
    }
    let active_weight_sum: f32 = stones.iter().map(|s| s.visual_weight).sum();
    let true_free_ratio = free as f32 / window as f32;
    let visual_free_share = (true_free_ratio * 0.9).clamp(0.06, 0.17);
    let free_weight = active_weight_sum * (visual_free_share / (1.0 - visual_free_share));
    let free_label = t!("conversation_transcript.usage.report.free_stone").into_owned();
    let stone = GardenStone {
        id: "free".into(),
        title: free_label.clone(),
        short: free_label,
        tokens: free,
        fill: palette.free_fill,
        rim: palette.free_rim,
        dot: palette.free_dot,
        glyph: StoneGlyph::None,
        hint: t!("conversation_transcript.usage.report.free_stone_hint").into_owned(),
        is_free: true,
        visual_weight: free_weight,
    };
    Some(stone)
}

#[cfg(test)]
mod tests;
