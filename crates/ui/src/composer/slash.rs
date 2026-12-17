//! Slash-command interception (ADR-metadata-only-skill-advertising/0035): the composer recognizes
//! `/compact`, `/plan`, `/init`, `/provider`, `/goal`, `/workflow`, and
//! `/side` on submit and handles them itself — the raw directive never
//! becomes a prompt. Skill invocation is NOT a slash
//! directive anymore (ADR-skill-invocation-is-an-inline-mention): skills ride ordinary messages as inline `$`
//! mentions, and the `/` popup below just inserts their link form. Pure over
//! the input text so the recognition is unit-testable per the picker-logic
//! pattern. Also owns the `/` popup's mixed-source candidate model (skills +
//! provider commands).

use std::borrow::Cow;

use holt_proto::{SkillListing, SkillRoot, SlashCommand};

use crate::i18n::t;

/// The prompt `/init` submits as an ordinary message (the codex/opencode
/// shape): the composer swaps the directive for this template at send time,
/// and the agent explores the workspace with its regular tools and writes
/// AGENTS.md itself. Bundled, never read from the filesystem.
pub(crate) const INIT_PROMPT: &str = include_str!("init_prompt.md");

/// The chipped directives' identity glyphs (the state card's icons, the
/// workflow row's for `/workflow`): the slash menu's rows and the
/// composer's directive chip share them, so picking `/goal` reads the same
/// as the goal card it arms.
pub(crate) const MODE_COMMANDS: [(&str, &str); 5] = [
    ("goal", crate::icons::TARGET),
    ("plan", crate::icons::CHECKLIST),
    ("provider", crate::icons::CLOUD),
    ("workflow", crate::icons::WIDGET),
    ("side", crate::icons::CHAT_ROUND_LINE),
];

/// The `/side` directive's command name — the synthetic popup row and the
/// submit-path arm both key on it.
pub(crate) const SIDE_COMMAND: &str = "side";

/// What the composer learned from one input string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Parsed {
    /// Ordinary text — send it as the prompt, untouched. Inline `$skill`
    /// mentions ride along and resolve at engine admission (ADR-skill-invocation-is-an-inline-mention).
    Plain,
    /// `/compact` — intercepted; never sent as prompt text (ADR-compaction-is-not-a-turn).
    Compact,
    /// `/compact` with arguments — still intercepted, with the usage
    /// message for the composer to surface.
    MalformedCompact,
    /// `/plan [off | <task>]` — intercepted; the raw directive never
    /// becomes prompt text (ADR-plan-mode-is-an-independent-approval-checkpoint).
    Plan { action: PlanAction },
    /// `/init` — intercepted; the send path swaps it for [`INIT_PROMPT`]
    /// and queues that as an ordinary message.
    Init,
    /// `/init` with arguments — still intercepted, with the usage message
    /// for the composer to surface.
    MalformedInit,
    /// `/provider [off | <task>]` — Provider Mode (ADR-provider-mode-is-a-chat-mode); the raw
    /// directive never becomes prompt text.
    Provider { action: ProviderAction },
    /// `/goal` forms (ADR-goal-mode-verified-loop-at-turn-settle); the raw directive never becomes prompt text.
    Goal { action: GoalAction },
    /// `/goal` with nothing after it — intercepted, with the usage message
    /// for the composer to surface.
    MalformedGoal,
    /// `/workflow <task>` — sent as an ordinary message carrying the
    /// workflow marker block (`crate::workflow`); no chat state changes.
    Workflow(String),
    /// `/workflow` with nothing after it — the usage message.
    MalformedWorkflow,
    /// `/side [content]` (dynamic-orchestration task 14): intercepted —
    /// never queued, never Steer, never a script command. `None` opens an
    /// empty side-chat draft (nothing is sent); `Some` seeds the draft and
    /// submits it once. Offered only where the engine serves task
    /// conversations; an old backend leaves the text an ordinary message.
    Side(Option<String>),
}

/// One `/goal` form (ADR-goal-mode-verified-loop-at-turn-settle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GoalAction {
    /// `/goal <objective>` — start a goal when the chat has none.
    Set(String),
    /// `/goal off` — drop it (queued continuations are swept).
    Clear,
    /// `/goal pause` / `/goal resume` — stop or restart the loop while
    /// keeping the objective.
    Pause,
    Resume,
}

/// One `/plan` form (ADR-plan-mode-is-an-independent-approval-checkpoint).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanAction {
    /// `/plan` — enter Plan Mode on the current chat.
    Enter,
    /// `/plan off` — leave Plan Mode on the current chat (or drop the
    /// canvas draft).
    Exit,
    /// `/plan <task>` — enter Plan Mode and send the task as the first
    /// planning input.
    Task(String),
}

/// One `/provider` form (ADR-provider-mode-is-a-chat-mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProviderAction {
    /// `/provider` — enter Provider Mode on the current chat (or the
    /// new-chat draft).
    Enter,
    /// `/provider off` — leave it.
    Exit,
    /// `/provider <task>` — enter and send the task as the first message.
    Task(String),
}

/// One `/` popup row, from either source: a catalog skill (ADR-skills-referenced-in-place-from-standard-roots —
/// provider-agnostic, survives provider switches) or a provider
/// prompt-prefix completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashCandidate {
    Skill {
        name: String,
        description: String,
        /// Absolute `SKILL.md` path — the linked mention's target (ADR-skill-invocation-is-an-inline-mention).
        file: String,
        /// The source root, shown as the row's right-aligned tag.
        root: SkillRoot,
    },
    Command {
        name: String,
        description: String,
        input_hint: Option<String>,
    },
}

impl SlashCandidate {
    /// The row's identity glyph: skills carry the cube; a mode directive
    /// carries its state-card icon, any other command the generic glyph.
    pub(crate) fn icon(&self) -> &'static str {
        match self {
            SlashCandidate::Skill { .. } => crate::icons::CUBE,
            SlashCandidate::Command { name, .. } => MODE_COMMANDS
                .iter()
                .find(|(command, _)| command == name)
                .map(|(_, icon)| *icon)
                .unwrap_or(crate::icons::COMMAND),
        }
    }

    /// What accepting fills into the composer: the skill's linked mention
    /// form `[$name](SKILL.md path)` (ADR-skill-invocation-is-an-inline-mention) — ready for surrounding
    /// instructions and submit — or `/name` for a command (`/compact` and
    /// `/init` submit on accept; there is nothing to edit).
    pub(crate) fn title(&self) -> String {
        match self {
            SlashCandidate::Skill { name, file, .. } => format!("[${name}]({file})"),
            SlashCandidate::Command { name, .. } => format!("/{name}"),
        }
    }

    /// The row's primary label: the bare name for skills and commands
    /// alike (reference menu style). The fill text keeps the slash —
    /// see [`Self::title`].
    pub(crate) fn row_label(&self) -> String {
        match self {
            SlashCandidate::Skill { name, .. } | SlashCandidate::Command { name, .. } => {
                name.to_string()
            }
        }
    }

    /// The row's secondary line.
    pub(crate) fn description(&self) -> String {
        match self {
            SlashCandidate::Skill { description, .. } => description.clone(),
            SlashCandidate::Command {
                description,
                input_hint: Some(hint),
                ..
            } if description.is_empty() => wrap_hint(hint),
            SlashCandidate::Command {
                description,
                input_hint: Some(hint),
                ..
            } => format!("{description} · {}", wrap_hint(hint)),
            SlashCandidate::Command {
                description,
                input_hint: None,
                ..
            } => description.clone(),
        }
    }

    /// What per-keystroke local filtering matches against: name plus
    /// description for skills and commands alike (typing `co` still
    /// finds `compact`).
    pub(crate) fn filter_label(&self) -> String {
        match self {
            SlashCandidate::Skill {
                name, description, ..
            } => format!("{name} {description}"),
            SlashCandidate::Command { .. } => {
                format!("{} {}", self.row_label(), self.description())
            }
        }
    }

    /// The right-aligned source-root tag; commands carry none. The two
    /// location roots translate; `holt` is the built-in skills' brand name
    /// and stays as-is.
    pub(crate) fn root_tag(&self) -> Option<Cow<'static, str>> {
        match self {
            SlashCandidate::Skill { root, .. } => Some(match root {
                SkillRoot::Project => t!("composer_input.slash_popup.root_project"),
                SkillRoot::Personal => t!("composer_input.slash_popup.root_personal"),
                SkillRoot::Holt => Cow::Borrowed("holt"),
            }),
            SlashCandidate::Command { .. } => None,
        }
    }
}

/// Merge the popup's two sources: the provider's commands first, invocable
/// skills after. The valid-entry filter rides the listing's shape — only
/// `skills` entries are invocable; shadowed and invalid entries never
/// enter the menu. Skills the user disabled on the Skills settings page
/// (`disabled`, by catalog-unique name) are hidden too. `init_unavailable`
/// drops the `/init` command — the Home space has no repository to
/// bootstrap (ADR-home-space-for-project-less-chats).
pub(crate) fn popup_candidates(
    listing: &SkillListing,
    commands: &[SlashCommand],
    disabled: &[String],
    init_unavailable: bool,
) -> Vec<SlashCandidate> {
    commands
        .iter()
        .filter(|command| !(init_unavailable && command.name == "init"))
        .map(|command| SlashCandidate::Command {
            name: command.name.clone(),
            description: command.description.clone(),
            input_hint: command.input_hint.clone(),
        })
        .chain(
            listing
                .skills
                .iter()
                .filter(|skill| !disabled.iter().any(|name| name == &skill.name))
                .map(|skill| SlashCandidate::Skill {
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    file: skill.file.clone(),
                    root: skill.root,
                }),
        )
        .collect()
}

/// Recognize the leading slash directive (never `/skill` anymore — skills
/// are inline `$` mentions, ADR-skill-invocation-is-an-inline-mention).
pub(crate) fn parse(text: &str) -> Parsed {
    parse_compact(text)
}

/// The synthetic `/side` popup row — offered by the composer only where
/// the engine serves task conversations (an old backend hides it).
pub(crate) fn side_candidate() -> SlashCandidate {
    SlashCandidate::Command {
        name: SIDE_COMMAND.to_string(),
        description: t!("composer_input.slash_popup.side_description").into_owned(),
        input_hint: Some(t!("composer_input.slash_popup.side_hint").into_owned()),
    }
}

/// Bracket a command's input hint — unless the hint already carries its own
/// brackets (`<task>`, `[objective | off]`); double-wrapping read as a
/// template typo in the /workflow row (issue #85).
fn wrap_hint(hint: &str) -> String {
    if hint.starts_with('<') && hint.ends_with('>') || hint.starts_with('[') && hint.ends_with(']')
    {
        hint.to_owned()
    } else {
        format!("<{hint}>")
    }
}

/// `/compact` takes no arguments; `/compacted`-style longer words stay
/// plain text (and `/plan` gets its turn next in the chain).
fn parse_compact(text: &str) -> Parsed {
    let Some(rest) = text.trim_start().strip_prefix("/compact") else {
        return parse_plan(text);
    };
    if rest.is_empty() || rest.trim().is_empty() {
        return Parsed::Compact;
    }
    if rest.starts_with(char::is_whitespace) {
        return Parsed::MalformedCompact;
    }
    // `/compacted …` and friends are ordinary text.
    Parsed::Plain
}

/// `/plan` forms (ADR-plan-mode-is-an-independent-approval-checkpoint): bare `/plan` enters, `/plan off` leaves, and
/// `/plan <task>` enters with the task as the first planning input.
/// `/planner`-style longer words and mid-text directives stay ordinary text.
fn parse_plan(text: &str) -> Parsed {
    let Some(rest) = text.trim_start().strip_prefix("/plan") else {
        return parse_init(text);
    };
    if rest.is_empty() || rest.trim().is_empty() {
        return Parsed::Plan {
            action: PlanAction::Enter,
        };
    }
    if !rest.starts_with(char::is_whitespace) {
        // `/planner` and friends are ordinary text.
        return Parsed::Plain;
    }
    let rest = rest.trim();
    let action = if rest == "off" {
        PlanAction::Exit
    } else {
        PlanAction::Task(rest.to_string())
    };
    Parsed::Plan { action }
}

/// `/init` takes no arguments (same shape as `/compact`);
/// `/initialize`-style longer words stay plain text.
fn parse_init(text: &str) -> Parsed {
    let Some(rest) = text.trim_start().strip_prefix("/init") else {
        return parse_provider(text);
    };
    if rest.is_empty() || rest.trim().is_empty() {
        return Parsed::Init;
    }
    if rest.starts_with(char::is_whitespace) {
        return Parsed::MalformedInit;
    }
    Parsed::Plain
}

/// `/provider` forms (ADR-provider-mode-is-a-chat-mode): bare enters, `off` leaves, the rest is the
/// first task.
fn parse_provider(text: &str) -> Parsed {
    let Some(rest) = text.trim_start().strip_prefix("/provider") else {
        return parse_goal(text);
    };
    if rest.trim().is_empty() {
        return Parsed::Provider {
            action: ProviderAction::Enter,
        };
    }
    if !rest.starts_with(char::is_whitespace) {
        return Parsed::Plain;
    }
    let rest = rest.trim();
    let action = if rest == "off" {
        ProviderAction::Exit
    } else {
        ProviderAction::Task(rest.to_string())
    };
    Parsed::Provider { action }
}

/// `/goal` forms (ADR-goal-mode-verified-loop-at-turn-settle): `/goal <objective>` sets, `off` clears,
/// `pause`/`resume` drive the loop. A bare `/goal` is the usage message;
/// `/goalkeeper`-style longer words stay ordinary text.
fn parse_goal(text: &str) -> Parsed {
    let Some(rest) = text.trim_start().strip_prefix("/goal") else {
        return parse_workflow(text);
    };
    if rest.trim().is_empty() {
        return Parsed::MalformedGoal;
    }
    if !rest.starts_with(char::is_whitespace) {
        return Parsed::Plain;
    }
    let rest = rest.trim();
    let action = match rest {
        "off" => GoalAction::Clear,
        "pause" => GoalAction::Pause,
        "resume" => GoalAction::Resume,
        _ => GoalAction::Set(rest.to_string()),
    };
    Parsed::Goal { action }
}

/// `/side [content]`: a bare `/side` opens an empty draft, `/side <content>`
/// seeds and submits one; `/sidebar`-style longer words and mid-text
/// directives stay ordinary text.
fn parse_side(text: &str) -> Parsed {
    let Some(rest) = text.trim_start().strip_prefix("/side") else {
        return Parsed::Plain;
    };
    if rest.is_empty() || rest.trim().is_empty() {
        return Parsed::Side(None);
    }
    if !rest.starts_with(char::is_whitespace) {
        return Parsed::Plain;
    }
    Parsed::Side(Some(rest.trim().to_string()))
}

/// `/workflow <task>`: the task is required — a bare `/workflow` is the
/// usage message; `/workflows`-style longer words stay ordinary text.
fn parse_workflow(text: &str) -> Parsed {
    let Some(rest) = text.trim_start().strip_prefix("/workflow") else {
        return parse_side(text);
    };
    if rest.trim().is_empty() {
        return Parsed::MalformedWorkflow;
    }
    if !rest.starts_with(char::is_whitespace) {
        return Parsed::Plain;
    }
    Parsed::Workflow(rest.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_compact_and_refuses_arguments() {
        assert_eq!(parse("/compact"), Parsed::Compact);
        assert_eq!(parse("  /compact  "), Parsed::Compact);
        // Arguments are refused — still intercepted, usage surfaced.
        assert_eq!(parse("/compact now"), Parsed::MalformedCompact);
        // Longer words stay ordinary text.
        assert_eq!(parse("/compacted"), Parsed::Plain);
        assert_eq!(parse("/compaction please"), Parsed::Plain);
        // Mid-text directives stay ordinary text.
        assert_eq!(parse("please /compact"), Parsed::Plain);
    }

    #[test]
    fn recognizes_plan_forms() {
        assert_eq!(
            parse("/plan"),
            Parsed::Plan {
                action: PlanAction::Enter
            }
        );
        assert_eq!(
            parse("  /plan   "),
            Parsed::Plan {
                action: PlanAction::Enter
            }
        );
        assert_eq!(
            parse("/plan off"),
            Parsed::Plan {
                action: PlanAction::Exit
            }
        );
        assert_eq!(
            parse("/plan redesign the ingest pipeline"),
            Parsed::Plan {
                action: PlanAction::Task("redesign the ingest pipeline".into())
            }
        );
        // Task text is verbatim (trimmed), not split.
        assert_eq!(
            parse("  /plan  add /plan-aware docs "),
            Parsed::Plan {
                action: PlanAction::Task("add /plan-aware docs".into())
            }
        );
    }

    #[test]
    fn plan_longer_words_and_mid_text_stay_plain() {
        assert_eq!(parse("/planner"), Parsed::Plain);
        assert_eq!(parse("/plans status"), Parsed::Plain);
        assert_eq!(parse("please /plan off"), Parsed::Plain);
        assert_eq!(parse(""), Parsed::Plain);
    }

    #[test]
    fn recognizes_provider_forms() {
        let provider = |action| Parsed::Provider { action };
        assert_eq!(parse("/provider"), provider(ProviderAction::Enter));
        assert_eq!(parse("  /provider  "), provider(ProviderAction::Enter));
        assert_eq!(parse("/provider off"), provider(ProviderAction::Exit));
        assert_eq!(
            parse("/provider add DeepSeek"),
            provider(ProviderAction::Task("add DeepSeek".into()))
        );
        assert_eq!(parse("/providers"), Parsed::Plain);
        assert_eq!(parse("please /provider"), Parsed::Plain);
    }

    #[test]
    fn recognizes_goal_forms() {
        let goal = |action| Parsed::Goal { action };
        assert_eq!(
            parse("/goal ship the login page"),
            goal(GoalAction::Set("ship the login page".into()))
        );
        assert_eq!(parse("  /goal  off "), goal(GoalAction::Clear));
        assert_eq!(parse("/goal pause"), goal(GoalAction::Pause));
        assert_eq!(parse("/goal resume"), goal(GoalAction::Resume));
        assert_eq!(parse("/goal"), Parsed::MalformedGoal);
        assert_eq!(parse("/goal   "), Parsed::MalformedGoal);
        assert_eq!(parse("/goalkeeper"), Parsed::Plain);
        assert_eq!(parse("please /goal off"), Parsed::Plain);
    }

    #[test]
    fn recognizes_workflow_and_requires_a_task() {
        assert_eq!(
            parse("  /workflow  audit the engine "),
            Parsed::Workflow("audit the engine".into())
        );
        assert_eq!(parse("/workflow"), Parsed::MalformedWorkflow);
        assert_eq!(parse("/workflow   "), Parsed::MalformedWorkflow);
        assert_eq!(parse("/workflows"), Parsed::Plain);
        assert_eq!(parse("run /workflow x"), Parsed::Plain);
    }

    #[test]
    fn recognizes_init_and_refuses_arguments() {
        assert_eq!(parse("/init"), Parsed::Init);
        assert_eq!(parse("  /init  "), Parsed::Init);
        // Arguments are refused — still intercepted, usage surfaced.
        assert_eq!(parse("/init deeper on tests"), Parsed::MalformedInit);
        // Longer words stay ordinary text.
        assert_eq!(parse("/initialize"), Parsed::Plain);
        // Mid-text directives stay ordinary text.
        assert_eq!(parse("please /init"), Parsed::Plain);
    }

    /// `/side` forms: bare opens a draft, with content seeds and submits,
    /// longer words and mid-text stay plain.
    #[test]
    fn recognizes_side_forms() {
        assert_eq!(parse("/side"), Parsed::Side(None));
        assert_eq!(parse("  /side   "), Parsed::Side(None));
        assert_eq!(
            parse("/side where should the search box go?"),
            Parsed::Side(Some("where should the search box go?".into()))
        );
        assert_eq!(parse("/sidebar"), Parsed::Plain);
        assert_eq!(parse("/sidekick what"), Parsed::Plain);
        assert_eq!(parse("please /side x"), Parsed::Plain);
    }

    /// The synthetic `/side` row carries the side-chat glyph and a hint.
    #[test]
    fn side_candidate_carries_its_glyph_and_hint() {
        let _locale = crate::i18n::tests::locale_lock();
        let candidate = side_candidate();
        assert_eq!(candidate.row_label(), "side");
        assert_eq!(candidate.title(), "/side");
        assert_eq!(candidate.icon(), crate::icons::CHAT_ROUND_LINE);
        assert_eq!(
            candidate.root_tag(),
            None,
            "a command carries no source-root tag"
        );
    }

    #[test]
    fn longer_words_and_mid_text_directives_stay_plain() {
        assert_eq!(parse("/compacted"), Parsed::Plain);
        assert_eq!(parse("/compaction please"), Parsed::Plain);
        assert_eq!(parse("please /compact"), Parsed::Plain);
        // `/skill` is no longer a directive: skills ride inline mentions.
        assert_eq!(parse("/skill grill"), Parsed::Plain);
        assert_eq!(parse("/skills grill"), Parsed::Plain);
        assert_eq!(parse("just a normal prompt"), Parsed::Plain);
        assert_eq!(parse(""), Parsed::Plain);
    }

    fn listing_entry(name: &str, description: &str) -> holt_proto::SkillEntry {
        holt_proto::SkillEntry {
            name: name.into(),
            description: description.into(),
            file: format!("/roots/{name}/SKILL.md"),
            root: holt_proto::SkillRoot::Personal,
            disable_model_invocation: false,
            content: String::new(),
        }
    }

    #[test]
    fn popup_candidates_merge_commands_before_skills() {
        let _locale = crate::i18n::tests::locale_lock();
        let listing = SkillListing {
            skills: vec![listing_entry("grill", "Grill a plan.")],
            ..SkillListing::default()
        };
        let commands = vec![SlashCommand {
            name: "compact".into(),
            description: "Compact the session.".into(),
            input_hint: None,
        }];
        let candidates = popup_candidates(&listing, &commands, &[], false);
        assert_eq!(
            candidates,
            vec![
                SlashCandidate::Command {
                    name: "compact".into(),
                    description: "Compact the session.".into(),
                    input_hint: None,
                },
                SlashCandidate::Skill {
                    name: "grill".into(),
                    description: "Grill a plan.".into(),
                    file: "/roots/grill/SKILL.md".into(),
                    root: SkillRoot::Personal,
                },
            ]
        );
        // The fill text is the linked mention form (ADR-skill-invocation-is-an-inline-mention) — ready for
        // surrounding instructions and submit — while the ROW shows the
        // bare name and its root tag.
        assert_eq!(candidates[1].title(), "[$grill](/roots/grill/SKILL.md)");
        assert_eq!(candidates[1].row_label(), "grill");
        assert_eq!(
            candidates[1].root_tag(),
            Some(t!("composer_input.slash_popup.root_personal"))
        );
        assert_eq!(candidates[0].row_label(), "compact");
        assert_eq!(candidates[0].root_tag(), None);
        // Filtering matches name+description for both sources.
        assert!(candidates[1].filter_label().contains("Grill a plan."));
        assert!(candidates[0].filter_label().starts_with("compact"));
    }

    #[test]
    fn mode_commands_carry_their_chat_control_icons() {
        let icon_of = |name: &str| {
            SlashCandidate::Command {
                name: name.into(),
                description: String::new(),
                input_hint: None,
            }
            .icon()
        };
        assert_eq!(icon_of("goal"), crate::icons::TARGET);
        assert_eq!(icon_of("plan"), crate::icons::CHECKLIST);
        assert_eq!(icon_of("provider"), crate::icons::CLOUD);
        assert_eq!(icon_of("compact"), crate::icons::COMMAND);
        assert_eq!(
            SlashCandidate::Skill {
                name: "grill".into(),
                description: String::new(),
                file: "/roots/grill/SKILL.md".into(),
                root: SkillRoot::Personal,
            }
            .icon(),
            crate::icons::CUBE
        );
    }

    /// The Home space never offers `/init` (ADR-home-space-for-project-less-chats): the flag drops that
    /// one command and nothing else.
    #[test]
    fn popup_candidates_drop_init_for_the_home_space() {
        let commands = vec![
            SlashCommand {
                name: "compact".into(),
                description: "Compact.".into(),
                input_hint: None,
            },
            SlashCommand {
                name: "init".into(),
                description: "Generate AGENTS.md.".into(),
                input_hint: None,
            },
        ];
        let listing = SkillListing::default();
        let candidates = popup_candidates(&listing, &commands, &[], true);
        let names: Vec<String> = candidates
            .iter()
            .map(|candidate| candidate.row_label().to_string())
            .collect();
        assert_eq!(names, ["compact".to_string()]);
        // Without the flag the command is back.
        let candidates = popup_candidates(&listing, &commands, &[], false);
        let names: Vec<String> = candidates
            .iter()
            .map(|candidate| candidate.row_label().to_string())
            .collect();
        assert_eq!(names, ["compact".to_string(), "init".to_string()]);
    }

    #[test]
    fn popup_candidates_take_only_invocable_entries_from_a_listing() {
        // Shadowed and invalid entries ride their own arrays; the menu
        // builds from `skills` alone — `disable-model-invocation` stays
        // manually invocable, so it stays.
        let listing = SkillListing {
            skills: vec![
                listing_entry("grill", "Grill a plan."),
                holt_proto::SkillEntry {
                    disable_model_invocation: true,
                    ..listing_entry("manual-only", "Forced by the user.")
                },
            ],
            shadowed: vec![holt_proto::ShadowedSkillEntry {
                name: "grill".into(),
                file: "/holt/skills/grill/SKILL.md".into(),
                root: holt_proto::SkillRoot::Holt,
                shadowed_by: holt_proto::SkillRoot::Project,
            }],
            invalid: vec![holt_proto::InvalidSkillEntry {
                file: "/repo/.agents/skills/draft/SKILL.md".into(),
                root: holt_proto::SkillRoot::Project,
                name: None,
                message: "description is required".into(),
            }],
        };
        let candidates = popup_candidates(&listing, &[], &[], false);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].title(), "[$grill](/roots/grill/SKILL.md)");
        assert_eq!(
            candidates[1].title(),
            "[$manual-only](/roots/manual-only/SKILL.md)"
        );
    }

    #[test]
    fn popup_candidates_hide_disabled_skills() {
        let listing = SkillListing {
            skills: vec![
                listing_entry("grill", "Grill a plan."),
                listing_entry("diagnose", "Diagnose a bug."),
            ],
            ..SkillListing::default()
        };
        let disabled = vec!["grill".to_string()];
        let candidates = popup_candidates(&listing, &[], &disabled, false);
        assert_eq!(
            candidates,
            vec![SlashCandidate::Skill {
                name: "diagnose".into(),
                description: "Diagnose a bug.".into(),
                file: "/roots/diagnose/SKILL.md".into(),
                root: SkillRoot::Personal,
            }]
        );
    }
}
