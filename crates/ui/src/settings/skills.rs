//! The Skills settings page: a master-detail surface over every catalog
//! entry across the three skill roots. The left column groups the catalog
//! (personal, project, holt) behind a name/description filter, each row
//! carrying its mode switch; the right pane shows the selected skill's
//! root, mode, path, description, and instructions body. Placement is
//! still the only way IN (a skill becomes available by being placed in a
//! root), but a disabled skill hides from the `/` menu and a `$` mention
//! naming it is refused at submit (ADR-skill-invocation-is-an-inline-mention).
//! The disabled set persists by catalog-unique name in `ui-settings.json`
//! (`disabledSkills`); the manual-only set — skills that stay invocable but
//! stop costing advertisement context — persists engine-side through
//! `SaveSkillSettings`
//! (ADR-skill-advertisement-opt-out-is-per-skill-device-setting).

use std::borrow::Cow;

use gpui::{
    AnyElement, Context, Entity, IntoElement, Render, SharedString, Subscription, Task, Window,
    div, prelude::*, px,
};
use holt_proto::{
    InvalidSkillEntry, ShadowedSkillEntry, SkillEntry, SkillListing, SkillRoot, SkillSettingsState,
};
use holt_rpc::methods;

use crate::{
    composer::{ComposerInput, ComposerInputEvent},
    i18n::t,
    motion::AnimationExt as _,
    popover::{self, Loadable},
    settings::{self, SavePolicy, widgets},
    state::AppState,
    theme::{Theme, ink},
};

/// The detail pane's entrance: a short fade with an 8px slide from the
/// right edge, so opening a skill reads as a panel arriving rather than
/// popping into place.
const DETAIL_IN: crate::motion::MotionSpec =
    crate::motion::MotionSpec::new(200, crate::motion::EASE_OUT_EXPO);

/// One rendered catalog row, carrying everything the page explains: the
/// invocable winners, the shadowed losers, and the loader's diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SkillRow {
    Ok(SkillEntry),
    Shadowed(ShadowedSkillEntry),
    Invalid(InvalidSkillEntry),
}

/// Assemble the page's rows from a listing: invocable skills first, then
/// shadowed entries, then invalid ones — each group in catalog order.
fn skill_rows(listing: &SkillListing) -> Vec<SkillRow> {
    listing
        .skills
        .iter()
        .cloned()
        .map(SkillRow::Ok)
        .chain(listing.shadowed.iter().cloned().map(SkillRow::Shadowed))
        .chain(listing.invalid.iter().cloned().map(SkillRow::Invalid))
        .collect()
}

impl SkillRow {
    fn name(&self) -> String {
        match self {
            SkillRow::Ok(skill) => skill.name.clone(),
            SkillRow::Shadowed(entry) => entry.name.clone(),
            // A parse failure may have no name; the file stands in.
            SkillRow::Invalid(entry) => entry
                .name
                .clone()
                .unwrap_or_else(|| file_basename(&entry.file)),
        }
    }

    fn root(&self) -> SkillRoot {
        match self {
            SkillRow::Ok(skill) => skill.root,
            SkillRow::Shadowed(entry) => entry.root,
            SkillRow::Invalid(entry) => entry.root,
        }
    }

    /// The source file — unique per row, so it doubles as the element id key
    /// (stable ids are what make gpui's hover repaint on the transition).
    fn file(&self) -> &str {
        match self {
            SkillRow::Ok(skill) => &skill.file,
            SkillRow::Shadowed(entry) => &entry.file,
            SkillRow::Invalid(entry) => &entry.file,
        }
    }
}

fn file_basename(path: &str) -> String {
    path.rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// The mode a skill shows: the file's frontmatter pin dominates, then the
/// engine's manual-only record, then the UI disabled set.
fn skill_mode(skill: &SkillEntry, manual_only: &[String], disabled: &[String]) -> SkillMode {
    let disabled = disabled.contains(&skill.name);
    if skill.disable_model_invocation {
        return if disabled {
            SkillMode::Disabled
        } else {
            SkillMode::ManualOnly
        };
    }
    if manual_only.contains(&skill.name) {
        SkillMode::ManualOnly
    } else if disabled {
        SkillMode::Disabled
    } else {
        SkillMode::Auto
    }
}

/// A root's display label — the catalog projection of the serialized
/// `SkillRoot` identity, so both the row's root chip and the
/// "shadowed by …" status read the same spelling.
fn root_label(root: SkillRoot) -> Cow<'static, str> {
    match root {
        SkillRoot::Project => t!("settings_providers_usage.skills.root_project"),
        SkillRoot::Personal => t!("settings_providers_usage.skills.root_personal"),
        SkillRoot::Holt => t!("settings_providers_usage.skills.root_holt"),
    }
}

/// A skill's user-controlled mode
/// (ADR-skill-advertisement-opt-out-is-per-skill-device-setting): Auto —
/// advertised in the system prompt and invocable; ManualOnly — invocable
/// through `$` mentions and the `/` menu but never advertised, so it costs
/// no context until used; Disabled — hidden from the `/` menu and refused
/// at submit. A frontmatter `disable-model-invocation` pins the file's
/// ManualOnly: the pinned row cycles between ManualOnly and Disabled only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillMode {
    Auto,
    ManualOnly,
    Disabled,
}

impl SkillMode {
    /// The state a click lands on. A file-pinned skill cannot reach Auto —
    /// the frontmatter always holds its advertisement back.
    fn next(self, pinned: bool) -> Self {
        match (self, pinned) {
            (SkillMode::Auto, _) => SkillMode::ManualOnly,
            (SkillMode::ManualOnly, false) => SkillMode::Disabled,
            (SkillMode::ManualOnly | SkillMode::Disabled, true) => SkillMode::ManualOnly,
            (SkillMode::Disabled, false) => SkillMode::Auto,
        }
    }

    fn label(self) -> Cow<'static, str> {
        match self {
            SkillMode::Auto => t!("settings_providers_usage.skills.mode_auto"),
            SkillMode::ManualOnly => t!("settings_providers_usage.skills.status_manual_only"),
            SkillMode::Disabled => t!("settings_providers_usage.skills.mode_disabled"),
        }
    }
}

pub struct SkillsPage {
    state: Entity<AppState>,
    listing: Loadable<SkillListing>,
    task: Option<Task<()>>,
    /// The engine's manual-only skill names (`SaveSkillSettings`'s record):
    /// skills that stay invocable but never ride the system prompt's
    /// advertisement block. Fetched beside the catalog on load; a save's
    /// reply (the engine's normalized list) becomes the page's truth.
    manual_only: Vec<String>,
    /// The last mode-switch flip and when it happened. The switch renders
    /// its animated variant only inside a short window after the click —
    /// the keyed element's first mount IS the transition — and the static
    /// switch (same end state) outside it, so opening the page or reloading
    /// the listing never replays every knob slide at once.
    toggle_flip: Option<(String, std::time::Instant)>,
    /// The filter field above the list.
    filter: Entity<ComposerInput>,
    _filter_events: Subscription,
    query: String,
    /// The detail pane's skill, keyed by its source file.
    selected: Option<String>,
    /// The list's scroll position, so a reload or a detail switch keeps it.
    list_scroll: gpui::ScrollHandle,
}

/// Rows matching the filter query, name/description/file searched
/// case-insensitively. Pure — the page re-derives it per render.
fn filter_rows(rows: Vec<SkillRow>, query: &str) -> Vec<SkillRow> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rows;
    }
    rows.into_iter()
        .filter(|row| {
            let haystack = match row {
                SkillRow::Ok(skill) => {
                    format!("{} {} {}", skill.name, skill.description, skill.file)
                }
                SkillRow::Shadowed(entry) => format!("{} {}", entry.name, entry.file),
                SkillRow::Invalid(entry) => format!("{} {}", row.name(), entry.file),
            };
            haystack.to_lowercase().contains(&query)
        })
        .collect()
}

impl SkillsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| {
            ComposerInput::new(t!("settings_providers_usage.skills.filter_placeholder"), cx)
        });
        let filter_events = cx.subscribe(&filter, |page: &mut Self, _, event, cx| {
            if matches!(event, ComposerInputEvent::Edited) {
                page.query = page.filter.read(cx).text().to_string();
                cx.notify();
            }
        });
        let mut page = Self {
            state,
            listing: Loadable::Idle,
            task: None,
            manual_only: Vec::new(),
            toggle_flip: None,
            filter,
            _filter_events: filter_events,
            query: String::new(),
            selected: None,
            list_scroll: gpui::ScrollHandle::new(),
        };
        page.load(cx);
        page
    }

    /// Fresh catalog scan from the engine — the filesystem is the registry,
    /// so every open reflects drops/edits since the last visit without a
    /// restart. The project root derives from the selected chat's cwd (or
    /// the picked space's folder).
    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.listing = Loadable::Error(crate::state::engine_not_connected().into());
            return;
        };
        let cwd = self.state.read(cx).skills_cwd();
        self.listing = Loadable::Loading;
        self.task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            if let Some(cwd) = &cwd {
                params.insert("cwd".into(), cwd.clone().into());
            }
            let result = engine
                .client()
                .call(methods::LIST_SKILLS, serde_json::Value::Object(params))
                .await;
            let settings_result = engine
                .client()
                .call(methods::GET_SKILL_SETTINGS, serde_json::json!({}))
                .await;
            this.update(cx, |page, cx| {
                page.listing = match result {
                    Ok(value) => match serde_json::from_value::<SkillListing>(value) {
                        Ok(listing) => {
                            // The page opens with no selection; a reload
                            // keeps a surviving pick and clears a vanished
                            // one.
                            let still_there = page.selected.as_ref().is_some_and(|selected| {
                                listing.skills.iter().any(|skill| &skill.file == selected)
                            });
                            if !still_there {
                                page.selected = None;
                            }
                            Loadable::Ready(listing)
                        }
                        Err(error) => Loadable::Error(error.to_string()),
                    },
                    // UnknownMethod is version skew, same as the composer's
                    // popup: name it rather than echoing the raw error.
                    Err(holt_rpc::RpcError::UnknownMethod(_)) => Loadable::Error(
                        t!("settings_providers_usage.skills.version_skew").into_owned(),
                    ),
                    Err(error) => Loadable::Error(error.to_string()),
                };
                // The manual-only record rides the same engine as the
                // catalog, so a failed read degrades to "everything
                // advertises" — the pre-record behavior — and the next save
                // or visit corrects the view.
                page.manual_only = settings_result
                    .ok()
                    .and_then(|value| serde_json::from_value::<SkillSettingsState>(value).ok())
                    .map(|state| state.settings.manual_only_skills)
                    .unwrap_or_default();
                cx.notify();
            })
            .ok();
        }));
    }

    /// Move one skill to `mode`: the disabled set stays a UI preference
    /// (a disabled skill hides from the `/` menu and a `$` mention naming
    /// it is refused at submit), while the manual-only set is the engine's
    /// record — saved through `SaveSkillSettings` and consulted when the
    /// engine builds the prompt's advertisement block.
    fn set_mode(&mut self, name: String, file: String, mode: SkillMode, cx: &mut Context<Self>) {
        settings::update(SavePolicy::Immediate, cx, |settings| match mode {
            SkillMode::Disabled => {
                if !settings.disabled_skills.contains(&name) {
                    settings.disabled_skills.push(name.clone());
                    settings.disabled_skills.sort();
                }
            }
            SkillMode::Auto | SkillMode::ManualOnly => {
                settings.disabled_skills.retain(|n| n != &name);
            }
        });
        // Optimistic local view, so rapid clicks compose before the reply
        // lands; the engine's normalized list overwrites it.
        let mut manual_only = std::mem::take(&mut self.manual_only);
        match mode {
            SkillMode::ManualOnly => {
                if !manual_only.contains(&name) {
                    manual_only.push(name.clone());
                }
            }
            SkillMode::Auto | SkillMode::Disabled => {
                manual_only.retain(|n| n != &name);
            }
        }
        self.save_manual_only(manual_only, cx);
        self.toggle_flip = Some((file, std::time::Instant::now()));
        cx.notify();
    }

    /// Persist the manual-only list through the engine; the reply's
    /// normalized list becomes the page's truth. A failure leaves the
    /// optimistic view in place — the next load re-syncs it.
    fn save_manual_only(&mut self, manual_only: Vec<String>, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.manual_only = manual_only.clone();
        let params = serde_json::json!({ "manualOnlySkills": manual_only });
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::SAVE_SKILL_SETTINGS, params)
                .await;
            this.update(cx, |page, cx| {
                if let Ok(value) = result
                    && let Ok(state) = serde_json::from_value::<SkillSettingsState>(value)
                {
                    page.manual_only = state.settings.manual_only_skills;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The mode switch one skill wears, animated only just after its own
    /// flip. Track colors carry the middle state: text for Auto, warning
    /// for ManualOnly, the gray off-track for Disabled — the mode label
    /// beside it spells the state out either way.
    fn skill_switch(&self, file: &str, mode: SkillMode, theme: &Theme) -> gpui::AnyElement {
        let animating = self.toggle_flip.as_ref().is_some_and(|(flipped, at)| {
            flipped == file && at.elapsed() < std::time::Duration::from_millis(400)
        });
        let (to_track, knob_left) = match mode {
            SkillMode::Auto => (theme.text, false),
            SkillMode::ManualOnly => (theme.warning_muted, false),
            SkillMode::Disabled => (ink(0.15), true),
        };
        let to_knob = if knob_left { ink(0.7) } else { theme.on_solid };
        let to_x = if knob_left { 2.0 } else { 16.0 };
        if !animating {
            return div()
                .flex_none()
                .w(px(32.0))
                .h(px(18.0))
                .rounded_full()
                .bg(to_track)
                .relative()
                .child(
                    div()
                        .absolute()
                        .top(px(2.0))
                        .left(px(to_x))
                        .size(px(14.0))
                        .rounded_full()
                        .bg(to_knob),
                )
                .into_any_element();
        }
        // The state in the key restarts gpui's element-id-keyed clock, so
        // the flip plays exactly once as the transition — from the opposite
        // pole, like the two-state switch it generalizes.
        let from_x = if knob_left { 16.0 } else { 2.0 };
        let from_track = if knob_left { theme.text } else { ink(0.15) };
        let from_knob = if knob_left { theme.on_solid } else { ink(0.7) };
        let key = format!("skill-switch-{file}-{mode:?}");
        let knob = div()
            .absolute()
            .top(px(2.0))
            .size(px(14.0))
            .rounded_full()
            .with_animation(
                SharedString::from(format!("{key}-knob")),
                crate::motion::TOGGLE.animation(),
                move |knob, progress| {
                    knob.left(px(crate::motion::lerp(from_x, to_x, progress)))
                        .bg(crate::motion::mix(from_knob, to_knob, progress))
                },
            );
        div()
            .flex_none()
            .w(px(32.0))
            .h(px(18.0))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .rounded_full()
                    .relative()
                    .child(knob)
                    .with_animation(
                        SharedString::from(format!("{key}-track")),
                        crate::motion::TOGGLE.animation(),
                        move |track, progress| {
                            track.bg(crate::motion::mix(from_track, to_track, progress))
                        },
                    ),
            )
            .into_any_element()
    }

    /// One list row: name over description, the mode label and its switch
    /// trailing. The selected row wears the wash.
    fn render_row(
        &self,
        row: &SkillRow,
        mode: SkillMode,
        selected: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let name = row.name();
        let file = row.file().to_string();
        let disabled = mode == SkillMode::Disabled;
        let mode_label: Option<gpui::SharedString> = match row {
            SkillRow::Ok(_) => Some(mode.label().into_owned().into()),
            SkillRow::Shadowed(entry) => Some(
                t!(
                    "settings_providers_usage.skills.status_shadowed",
                    root = root_label(entry.shadowed_by)
                )
                .into(),
            ),
            SkillRow::Invalid(_) => {
                Some(t!("settings_providers_usage.skills.status_invalid").into())
            }
        };
        let mode_color = match row {
            SkillRow::Invalid(_) => theme.danger_muted.opacity(0.9),
            SkillRow::Shadowed(_) => theme.warning_muted.opacity(0.9),
            _ => theme.text_muted.opacity(0.7),
        };
        let description: gpui::SharedString = match row {
            SkillRow::Ok(skill) => SharedString::from(skill.description.clone()),
            SkillRow::Shadowed(entry) => SharedString::from(entry.file.clone()),
            SkillRow::Invalid(entry) => SharedString::from(entry.message.clone()),
        };
        let description_color = match row {
            SkillRow::Invalid(_) => theme.danger_muted.opacity(0.9),
            _ if disabled => theme.text_muted.opacity(0.5),
            _ => theme.text_muted,
        };
        let title_color = if disabled {
            theme.text_muted
        } else {
            theme.text
        };
        let select_file = file.clone();
        let mut trailing = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .when_some(mode_label, |trailing, label| {
                trailing.child(
                    div()
                        .text_size(crate::typography::ui_rems(11.5))
                        .text_color(mode_color)
                        .child(label),
                )
            });
        if let SkillRow::Ok(skill) = row {
            let pinned = skill.disable_model_invocation;
            let toggle_name = name.clone();
            let toggle_file = file.clone();
            let toggle_selector = file.clone();
            trailing = trailing.child(
                div()
                    .id(SharedString::from(format!("skill-toggle-{file}")))
                    .debug_selector(move || format!("skill-toggle-{toggle_selector}"))
                    .flex_none()
                    .cursor_pointer()
                    .on_click(cx.listener(move |page, _, _, cx| {
                        cx.stop_propagation();
                        page.set_mode(
                            toggle_name.clone(),
                            toggle_file.clone(),
                            mode.next(pinned),
                            cx,
                        );
                    }))
                    .child(self.skill_switch(&file, mode, theme)),
            );
        }
        widgets::list_row()
            .id(SharedString::from(format!("skill-row-{file}")))
            .debug_selector(move || format!("skill-row-{file}"))
            .cursor_pointer()
            .when(selected, |row| row.bg(ink(0.05)))
            .when(!selected, |row| row.hover(|s| s.bg(ink(0.03))))
            .on_click(cx.listener(move |page, _, _, cx| {
                // Click selects; a second click on the same row clears it.
                page.selected = if page.selected.as_deref() == Some(select_file.as_str()) {
                    None
                } else {
                    Some(select_file.clone())
                };
                cx.notify();
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(title_color)
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(12.0))
                            .line_height(px(17.0))
                            .text_color(description_color)
                            .child(description),
                    ),
            )
            .child(trailing)
    }

    /// The right pane: the selected skill's facts and its instructions.
    fn render_detail(
        &self,
        row: Option<&SkillRow>,
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Nothing picked: the pane stays blank, no placeholder copy.
        let Some(row) = row else {
            return div().flex_1().into_any_element();
        };
        let name = row.name();
        let file = row.file().to_string();
        let disabled = settings::current(cx).disabled_skills;
        let mode = match row {
            SkillRow::Ok(skill) => skill_mode(skill, &self.manual_only, &disabled),
            _ => SkillMode::Auto,
        };
        let mode_label: gpui::SharedString = match row {
            SkillRow::Ok(_) => mode.label().into_owned().into(),
            SkillRow::Shadowed(_) => {
                t!("settings_providers_usage.skills.status_shadowed", root = "").into()
            }
            SkillRow::Invalid(_) => t!("settings_providers_usage.skills.status_invalid").into(),
        };
        let mut header = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(
                div()
                    .debug_selector(|| "skill-detail-name".into())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::typography::ui_rems(18.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(SharedString::from(name.clone())),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_muted.opacity(0.7))
                    .child(mode_label),
            );
        if let SkillRow::Ok(skill) = row {
            let pinned = skill.disable_model_invocation;
            let toggle_name = name.clone();
            let toggle_file = file.clone();
            header = header.child(
                div()
                    .id("skill-detail-toggle")
                    .debug_selector(|| "skill-detail-toggle".into())
                    .flex_none()
                    .cursor_pointer()
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.set_mode(
                            toggle_name.clone(),
                            toggle_file.clone(),
                            mode.next(pinned),
                            cx,
                        );
                    }))
                    .child(self.skill_switch(&file, mode, theme)),
            );
        }
        let info_row = |label: gpui::SharedString,
                        value: gpui::SharedString,
                        selector: &'static str,
                        theme: &Theme| {
            div()
                .w_full()
                .py(px(10.0))
                .border_b_1()
                .border_color(theme.border)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(16.0))
                .child(
                    div()
                        .flex_none()
                        .text_size(crate::typography::ui_rems(12.5))
                        .text_color(theme.text_muted)
                        .child(label),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .debug_selector(move || selector.to_string())
                        .flex_none()
                        .max_w(px(360.0))
                        .truncate()
                        .text_size(crate::typography::ui_rems(12.5))
                        .text_color(theme.text)
                        .child(value),
                )
        };
        let mut pane = div().flex().flex_col().gap(px(16.0)).child(header).child(
            div()
                .flex()
                .flex_col()
                .child(info_row(
                    t!("settings_providers_usage.skills.field_root").into(),
                    root_label(row.root()).into(),
                    "skill-detail-root",
                    theme,
                ))
                .child(info_row(
                    t!("settings_providers_usage.skills.field_mode").into(),
                    match row {
                        SkillRow::Ok(_) => mode.label().into_owned().into(),
                        SkillRow::Shadowed(entry) => t!(
                            "settings_providers_usage.skills.status_shadowed",
                            root = root_label(entry.shadowed_by)
                        )
                        .into(),
                        SkillRow::Invalid(_) => {
                            t!("settings_providers_usage.skills.status_invalid").into()
                        }
                    },
                    "skill-detail-mode",
                    theme,
                ))
                .child(info_row(
                    t!("settings_providers_usage.skills.field_path").into(),
                    SharedString::from(display_path(&file)),
                    "skill-detail-path",
                    theme,
                )),
        );
        match row {
            SkillRow::Ok(skill) => {
                pane = pane.child(
                    div()
                        .debug_selector(|| "skill-detail-description".into())
                        .text_size(crate::typography::ui_rems(13.5))
                        .line_height(px(21.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(skill.description.clone())),
                );
                if !skill.content.trim().is_empty() {
                    let tree = crate::markdown::parse_full(&skill.content);
                    let opts = crate::markdown::render::RenderOptions::settled(SharedString::from(
                        format!("skill-detail-{file}"),
                    ));
                    pane = pane.child(
                        div()
                            .debug_selector(|| "skill-detail-content".into())
                            .child(crate::markdown::render::render_tree(
                                &tree,
                                &opts,
                                theme,
                                window,
                                &|_| None,
                                &|_, _| None,
                            )),
                    );
                }
            }
            SkillRow::Shadowed(entry) => {
                pane = pane.child(
                    div()
                        .text_size(crate::typography::ui_rems(13.0))
                        .line_height(px(20.0))
                        .text_color(theme.warning_muted)
                        .child(t!(
                            "settings_providers_usage.skills.shadowed_detail",
                            root = root_label(entry.shadowed_by)
                        )),
                );
            }
            SkillRow::Invalid(entry) => {
                pane = pane.child(
                    div()
                        .text_size(crate::typography::ui_rems(13.0))
                        .line_height(px(20.0))
                        .text_color(theme.danger_muted)
                        .child(SharedString::from(entry.message.clone())),
                );
            }
        }
        pane.into_any_element()
    }
}

/// A path as the detail pane prints it: the home prefix folds to `~`.
fn display_path(path: &str) -> String {
    if let Some(home) = std::env::var_os("HOME").and_then(|home| home.to_str().map(str::to_owned))
        && let Some(rest) = path.strip_prefix(&home)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

impl Render for SkillsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let padded = |child: AnyElement| {
            div()
                .px(px(widgets::PAGE_SIDE_PADDING))
                .pt(px(24.0))
                .child(child)
                .into_any_element()
        };
        let body = match &self.listing {
            Loadable::Idle | Loadable::Loading => padded(
                popover::skeleton_rows("skills-skeleton", &theme, 4, cx.entity_id(), cx)
                    .into_any_element(),
            ),
            Loadable::Error(error) => {
                padded(widgets::error_strip(&theme, error.clone()).into_any_element())
            }
            Loadable::Ready(listing) => {
                let rows = skill_rows(listing);
                if rows.is_empty() {
                    // The fresh-machine case: an empty catalog is normal, not
                    // an error (ADR-skills-referenced-in-place-from-standard-roots).
                    padded(
                        div()
                            .mt(px(24.0))
                            .text_size(crate::typography::ui_rems(12.5))
                            .text_color(theme.text_muted)
                            .child(t!("settings_providers_usage.skills.empty"))
                            .into_any_element(),
                    )
                } else {
                    let filtered = filter_rows(rows.clone(), &self.query);
                    let disabled = settings::current(cx).disabled_skills;
                    let enabled_total = listing
                        .skills
                        .iter()
                        .filter(|skill| !disabled.iter().any(|name| name == &skill.name))
                        .count();
                    let total = listing.skills.len();
                    let selected = self
                        .selected
                        .as_ref()
                        .and_then(|file| rows.iter().find(|row| row.file() == file));
                    // Wide page margins at rest; once the detail column
                    // joins, both columns give that air back to the content.
                    let pane_pad = if selected.is_some() {
                        widgets::PAGE_SPLIT_SIDE_PADDING
                    } else {
                        widgets::PAGE_SIDE_PADDING
                    };
                    let left = {
                        let mut list = div()
                            .id("skills-list")
                            .debug_selector(|| "skills-list".into())
                            .track_scroll(&self.list_scroll)
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .pt(px(10.0))
                            .pb(px(10.0));
                        for root in [SkillRoot::Personal, SkillRoot::Project, SkillRoot::Holt] {
                            let mut group: Vec<&SkillRow> =
                                filtered.iter().filter(|row| row.root() == root).collect();
                            group.sort_by_key(|row| row.name());
                            if group.is_empty() {
                                continue;
                            }
                            list = list.child(
                                div()
                                    .mt(px(14.0))
                                    .mb(px(4.0))
                                    .px(px(12.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_size(crate::typography::ui_rems(10.5))
                                            .text_color(theme.text_muted.opacity(0.7))
                                            .child(SharedString::from(
                                                root_label(root).to_uppercase(),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(crate::typography::ui_rems(11.0))
                                            .text_color(theme.text_faint)
                                            .child(SharedString::from(group.len().to_string())),
                                    ),
                            );
                            for row in group {
                                let mode = match row {
                                    SkillRow::Ok(skill) => {
                                        skill_mode(skill, &self.manual_only, &disabled)
                                    }
                                    _ => SkillMode::Auto,
                                };
                                let is_selected = self
                                    .selected
                                    .as_deref()
                                    .is_some_and(|file| file == row.file());
                                list =
                                    list.child(self.render_row(row, mode, is_selected, &theme, cx));
                            }
                        }
                        if filtered.is_empty() {
                            list = list.child(
                                div()
                                    .px(px(12.0))
                                    .py(px(16.0))
                                    .text_size(crate::typography::ui_rems(12.5))
                                    .text_color(theme.text_faint)
                                    .child(t!("settings_providers_usage.skills.no_matches")),
                            );
                        }
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .px(px(pane_pad))
                            .pt(px(24.0))
                            .debug_selector(|| "skills-left".into())
                            .child(
                                // Deliberate master-detail masthead exception
                                // over `widgets::page_header` (16px): this
                                // header sits beside the 36px search input and
                                // must outrank the right detail pane's 18px
                                // `skill-detail-name` heading.
                                div()
                                    .flex_none()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .text_size(crate::typography::ui_rems(22.0))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child(t!(
                                                "settings_providers_usage.skills.page_title"
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(crate::typography::ui_rems(14.0))
                                            .text_color(theme.text_muted.opacity(0.7))
                                            .child(SharedString::from(total.to_string())),
                                    )
                                    .child(div().flex_1())
                                    .child(
                                        div()
                                            .debug_selector(|| "skills-filter".into())
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .max_w(px(360.0))
                                            .h(px(36.0))
                                            .px(px(10.0))
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .rounded(px(9.0))
                                            .border_1()
                                            .border_color(theme.border)
                                            .bg(theme.input_glass_bg())
                                            .child(
                                                crate::icons::icon(crate::icons::MAGNIFER)
                                                    .size(px(14.0))
                                                    .flex_none()
                                                    .text_color(theme.text_muted.opacity(0.7)),
                                            )
                                            .child(
                                                div().flex_1().min_w_0().child(self.filter.clone()),
                                            ),
                                    ),
                            )
                            .child(list)
                            .child(
                                div()
                                    .debug_selector(|| "skills-footer".into())
                                    .flex_none()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .py(px(12.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(crate::typography::ui_rems(11.5))
                                    .text_color(theme.text_faint)
                                    .child(t!(
                                        "settings_providers_usage.skills.enabled_count",
                                        enabled = enabled_total,
                                        total = total
                                    )),
                            )
                            .into_any_element()
                    };
                    let mut split = div().size_full().flex().flex_row().child(left);
                    // No pick, no detail column at all: the list owns the
                    // full width until a row is selected.
                    if selected.is_some() {
                        split =
                            split.child(
                                // The width lives on this plain div: a relative
                                // width inside an animated wrapper has no parent
                                // track to resolve against.
                                div()
                                    .debug_selector(|| "skills-detail-pane".into())
                                    .flex_none()
                                    .w(gpui::relative(0.42))
                                    .min_w(px(360.0))
                                    .h_full()
                                    .border_l_1()
                                    .border_color(theme.border)
                                    .child(
                                        div()
                                            .id("skills-detail")
                                            .size_full()
                                            .overflow_y_scroll()
                                            .child(
                                                div()
                                                    .px(px(28.0))
                                                    .py(px(24.0))
                                                    .flex()
                                                    .flex_col()
                                                    .child(self.render_detail(
                                                        selected, window, &theme, cx,
                                                    ))
                                                    // Keyed by the picked file:
                                                    // every new selection replays
                                                    // the entrance, while a
                                                    // re-render of the same pick
                                                    // does not.
                                                    .with_animation(
                                                        SharedString::from(format!(
                                                            "skills-detail-in-{}",
                                                            selected
                                                                .map(SkillRow::file)
                                                                .unwrap_or_default()
                                                        )),
                                                        DETAIL_IN.animation(),
                                                        |el, t| {
                                                            el.relative()
                                                                .opacity(t)
                                                                .left(px(8.0 * (1.0 - t)))
                                                        },
                                                    ),
                                            ),
                                    ),
                            );
                    }
                    split.into_any_element()
                }
            }
        };
        div()
            .id("skills-page")
            .debug_selector(|| "skills-page".into())
            .size_full()
            .overflow_hidden()
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, root: SkillRoot) -> SkillEntry {
        SkillEntry {
            name: name.into(),
            description: "Does things.".into(),
            file: format!("/roots/{name}/SKILL.md"),
            root,
            disable_model_invocation: false,
            content: String::new(),
        }
    }

    /// A fake `ListSkills`/skill-settings engine and a mounted page — the
    /// master-detail flow needs a real window to measure and click.
    struct FakeSkillsEngine {
        listing: serde_json::Value,
        /// The stored manual-only record: GET echoes it, SAVE overwrites it.
        manual_only: std::sync::Mutex<Vec<String>>,
    }

    impl FakeSkillsEngine {
        fn saved_manual_only(&self) -> Vec<String> {
            self.manual_only
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for FakeSkillsEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
            if method == methods::LIST_SKILLS {
                return holt_rpc::RpcReply::value(&self.listing);
            }
            if method == methods::GET_SKILL_SETTINGS {
                let list = self.saved_manual_only();
                return holt_rpc::RpcReply::value(&serde_json::json!({
                    "settings": { "manualOnlySkills": list },
                }));
            }
            if method == methods::SAVE_SKILL_SETTINGS {
                let mut list: Vec<String> = params
                    .get("manualOnlySkills")
                    .and_then(serde_json::Value::as_array)
                    .map(|names| {
                        names
                            .iter()
                            .filter_map(|value| value.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                list.sort();
                list.dedup();
                *self
                    .manual_only
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = list.clone();
                return holt_rpc::RpcReply::value(&serde_json::json!({
                    "settings": { "manualOnlySkills": list },
                }));
            }
            Err(holt_rpc::RpcError::UnknownMethod(method.to_string()))
        }
    }

    fn skills_harness(
        cx: &mut gpui::TestAppContext,
        listing: serde_json::Value,
    ) -> (
        Entity<SkillsPage>,
        &mut gpui::VisualTestContext,
        std::sync::Arc<FakeSkillsEngine>,
        tokio::runtime::Runtime,
        tempfile::TempDir,
    ) {
        let engine = std::sync::Arc::new(FakeSkillsEngine {
            listing,
            manual_only: std::sync::Mutex::new(Vec::new()),
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
        });
        let state = cx.new(|_| AppState::new());
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine.clone())
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let (page, visual) = cx.add_window_view(|_window, cx| SkillsPage::new(state, cx));
        (page, visual, engine, runtime, dir)
    }

    fn pump(visual: &mut gpui::VisualTestContext, runtime: &tokio::runtime::Runtime) {
        for _ in 0..6 {
            runtime.block_on(async { tokio::task::yield_now().await });
            visual.run_until_parked();
        }
    }

    fn listing_json() -> serde_json::Value {
        serde_json::json!({
            "skills": [
                {
                    "name": "alpha",
                    "description": "First skill.",
                    "file": "/roots/alpha/SKILL.md",
                    "root": "personal",
                    "disableModelInvocation": false,
                    "content": "# Alpha\n\nAlpha body."
                },
                {
                    "name": "beta",
                    "description": "Second skill.",
                    "file": "/roots/beta/SKILL.md",
                    "root": "project",
                    "disableModelInvocation": false,
                    "content": "# Beta\n\nBeta body."
                }
            ],
            "shadowed": [],
            "invalid": []
        })
    }

    #[gpui::test]
    fn the_list_opens_empty_and_a_click_toggles_the_detail(cx: &mut gpui::TestAppContext) {
        let (page, visual, engine, runtime, _dir) = skills_harness(cx, listing_json());
        pump(visual, &runtime);

        assert!(visual.debug_bounds("skills-page").is_some());
        assert!(
            visual
                .debug_bounds("skill-row-/roots/alpha/SKILL.md")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("skill-row-/roots/beta/SKILL.md")
                .is_some()
        );
        // A first open picks nothing and shows no detail column.
        let selected = visual.read(|cx| page.read(cx).selected.clone());
        assert_eq!(selected, None, "no row is picked on open");
        assert!(visual.debug_bounds("skill-detail-pane").is_none());

        // One click selects, and the detail follows.
        let alpha = visual
            .debug_bounds("skill-row-/roots/alpha/SKILL.md")
            .unwrap();
        visual.simulate_click(alpha.center(), Default::default());
        visual.run_until_parked();
        let selected = visual.read(|cx| page.read(cx).selected.clone());
        assert_eq!(selected.as_deref(), Some("/roots/alpha/SKILL.md"));
        assert!(visual.debug_bounds("skill-detail-name").is_some());
        assert!(visual.debug_bounds("skill-detail-description").is_some());
        assert!(
            visual.debug_bounds("skill-detail-content").is_some(),
            "the instructions body renders on the right"
        );
        // Master-detail geometry: the pane sits right of the list, at the
        // 42% split, and its fact values have width.
        let left = visual.debug_bounds("skills-left").unwrap();
        let detail = visual.debug_bounds("skills-detail-pane").unwrap();
        let page_bounds = visual.debug_bounds("skills-page").unwrap();
        assert!(detail.left() >= left.right());
        let ratio = f32::from(detail.size.width) / f32::from(page_bounds.size.width);
        assert!(
            (ratio - 0.42).abs() < 0.06,
            "the detail pane keeps its 42% track, got {ratio}"
        );
        assert!(
            visual.debug_bounds("skill-detail-root").unwrap().size.width > px(10.0),
            "the Root value renders"
        );
        assert!(
            visual.debug_bounds("skill-detail-path").unwrap().size.width > px(10.0),
            "the Path value renders"
        );

        // A second click on the same row clears it again — and the detail
        // column retires with the selection.
        let alpha = visual
            .debug_bounds("skill-row-/roots/alpha/SKILL.md")
            .unwrap();
        visual.simulate_click(alpha.center(), Default::default());
        visual.run_until_parked();
        let selected = visual.read(|cx| page.read(cx).selected.clone());
        assert_eq!(selected, None, "the same row toggles off");
        assert!(visual.debug_bounds("skill-detail-pane").is_none());

        // Another row moves the pane.
        let beta = visual
            .debug_bounds("skill-row-/roots/beta/SKILL.md")
            .unwrap();
        visual.simulate_click(beta.center(), Default::default());
        visual.run_until_parked();
        let selected = visual.read(|cx| page.read(cx).selected.clone());
        assert_eq!(selected.as_deref(), Some("/roots/beta/SKILL.md"));

        // The filter narrows the list.
        let filter = visual.read(|cx| page.read(cx).filter.clone());
        filter.update(visual, |input, cx| input.set_text("alpha".to_string(), cx));
        pump(visual, &runtime);
        assert!(
            visual
                .debug_bounds("skill-row-/roots/alpha/SKILL.md")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("skill-row-/roots/beta/SKILL.md")
                .is_none(),
            "the filter drops the non-matching row"
        );

        // The row switch cycles the modes: Auto → ManualOnly saves the
        // engine-side record and leaves the disabled set alone; ManualOnly
        // → Disabled writes the disabled set and clears the record;
        // Disabled → Auto clears both.
        filter.update(visual, |input, cx| input.set_text(String::new(), cx));
        pump(visual, &runtime);
        let toggle = visual
            .debug_bounds("skill-toggle-/roots/beta/SKILL.md")
            .unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        pump(visual, &runtime);
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(
            disabled.is_empty(),
            "manual-only is not disabled: {disabled:?}"
        );
        assert_eq!(engine.saved_manual_only(), vec!["beta".to_string()]);
        let manual_only = visual.read(|cx| page.read(cx).manual_only.clone());
        assert_eq!(manual_only, vec!["beta".to_string()]);

        let toggle = visual
            .debug_bounds("skill-toggle-/roots/beta/SKILL.md")
            .unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        pump(visual, &runtime);
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(disabled.iter().any(|name| name == "beta"), "{disabled:?}");
        assert!(engine.saved_manual_only().is_empty());

        let toggle = visual
            .debug_bounds("skill-toggle-/roots/beta/SKILL.md")
            .unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        pump(visual, &runtime);
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(disabled.is_empty(), "{disabled:?}");
        assert!(engine.saved_manual_only().is_empty());
    }

    /// With the detail pane open on a narrow window the header's filter
    /// shrinks inside the list column instead of forcing the page wider.
    #[gpui::test]
    fn the_header_shrinks_with_the_split_pane(cx: &mut gpui::TestAppContext) {
        let (page, visual, _engine, runtime, _dir) = skills_harness(cx, listing_json());
        pump(visual, &runtime);

        let alpha = visual
            .debug_bounds("skill-row-/roots/alpha/SKILL.md")
            .unwrap();
        visual.simulate_click(alpha.center(), Default::default());
        visual.run_until_parked();
        visual.simulate_resize(gpui::size(px(820.0), px(620.0)));
        visual.run_until_parked();

        let filter = visual.debug_bounds("skills-filter").unwrap();
        let left = visual.debug_bounds("skills-left").unwrap();
        assert!(
            filter.right() <= left.right(),
            "the filter stays inside the list column: {filter:?} vs {left:?}"
        );
        assert!(
            filter.size.width < px(360.0),
            "the filter gives up its fixed track, got {:?}",
            filter.size.width
        );
        let list = visual.debug_bounds("skills-list").unwrap();
        let footer = visual.debug_bounds("skills-footer").unwrap();
        assert!(
            list.bottom() <= footer.top(),
            "the list still ends above the footer"
        );
        let _ = page;
    }

    /// At rest the page keeps the shared page margin on both sides — the
    /// margins every other Settings column is matched to — down to the
    /// narrowest real settings area: the 900px window minimum beside the
    /// 256px default sidebar. There the header's filter still sits inside
    /// the margins.
    #[gpui::test]
    fn the_resting_page_keeps_the_shared_margins_at_the_narrowest_width(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_page, visual, _engine, runtime, _dir) = skills_harness(cx, listing_json());
        pump(visual, &runtime);
        visual.simulate_resize(gpui::size(
            px(900.0 - crate::settings::SIDEBAR_DEFAULT),
            px(600.0),
        ));
        visual.run_until_parked();

        let left = visual.debug_bounds("skills-left").unwrap();
        let list = visual.debug_bounds("skills-list").unwrap();
        assert_eq!(
            list.left() - left.left(),
            px(widgets::PAGE_SIDE_PADDING),
            "the left margin is the shared page margin"
        );
        assert_eq!(
            left.right() - list.right(),
            px(widgets::PAGE_SIDE_PADDING),
            "the right margin is the shared page margin"
        );
        let filter = visual.debug_bounds("skills-filter").unwrap();
        assert!(
            filter.left() >= list.left() && filter.right() <= list.right(),
            "the filter stays inside the margins: {filter:?} vs {list:?}"
        );
    }

    #[gpui::test]
    fn the_list_scrolls_above_the_footer(cx: &mut gpui::TestAppContext) {
        // Thirty rows: the list must clip at the footer, never paint under it.
        let skills: Vec<serde_json::Value> = (0..30)
            .map(|index| {
                serde_json::json!({
                    "name": if index == 3 {
                        "a-very-long-unbroken-skill-name-that-must-truncate-instead-of-widening-the-row".to_string()
                    } else {
                        format!("skill-{index:02}")
                    },
                    "description": "A skill with a description that is long enough to truncate cleanly in the row.",
                    "file": format!("/roots/skill-{index:02}/SKILL.md"),
                    "root": "personal",
                    "disableModelInvocation": false,
                    "content": "Body."
                })
            })
            .collect();
        let listing = serde_json::json!({
            "skills": skills,
            "shadowed": [],
            "invalid": []
        });
        let (page, visual, _engine, runtime, _dir) = skills_harness(cx, listing);
        pump(visual, &runtime);

        // A laptop-sized window, the reference's real proportions.
        visual.simulate_resize(gpui::size(px(1000.0), px(620.0)));
        visual.run_until_parked();
        let page_bounds = visual.debug_bounds("skills-page").unwrap();
        let max_offset = visual.read(|cx| page.read(cx).list_scroll.max_offset());
        assert_eq!(max_offset.x, px(0.0), "the list never scrolls sideways");

        // Scrolled to the last row, the footer still sits below the list.
        visual.read(|cx| page.read(cx).list_scroll.scroll_to_item(29));
        visual.run_until_parked();
        let list = visual.debug_bounds("skills-list").unwrap();
        let footer = visual.debug_bounds("skills-footer").unwrap();
        assert!(
            list.bottom() <= footer.top(),
            "scrolled: list={list:?} footer={footer:?}"
        );
        // And hovering the last row keeps it that way.
        let last = visual
            .debug_bounds("skill-row-/roots/skill-29/SKILL.md")
            .unwrap();
        visual.simulate_mouse_move(last.center(), None, Default::default());
        visual.run_until_parked();
        let footer = visual.debug_bounds("skills-footer").unwrap();
        let list = visual.debug_bounds("skills-list").unwrap();
        assert!(
            list.bottom() <= footer.top(),
            "hovered: list={list:?} footer={footer:?}"
        );
        assert!(
            list.bottom() <= footer.top(),
            "the list ends above the footer: list={list:?} footer={footer:?}"
        );
        assert!(
            footer.bottom() <= page_bounds.bottom(),
            "the footer stays inside the page"
        );
        // The list is the scroll region, not the page.
        assert!(
            list.size.height < page_bounds.size.height,
            "the list is shorter than the page"
        );
        let _ = page;
    }

    #[test]
    fn the_filter_searches_names_descriptions_and_files() {
        let listing = SkillListing {
            skills: vec![
                SkillEntry {
                    description: "Grill a plan.".into(),
                    ..entry("grill", SkillRoot::Project)
                },
                SkillEntry {
                    description: "Deploy the app.".into(),
                    ..entry("deploy", SkillRoot::Personal)
                },
            ],
            ..Default::default()
        };
        let rows = skill_rows(&listing);
        assert_eq!(filter_rows(rows.clone(), "grill").len(), 1);
        assert_eq!(filter_rows(rows.clone(), "DEPLOY").len(), 1);
        assert_eq!(
            filter_rows(rows.clone(), "roots/deploy").len(),
            1,
            "the file path is searched too"
        );
        assert_eq!(filter_rows(rows.clone(), "nothing").len(), 0);
        assert_eq!(filter_rows(rows.clone(), "  ").len(), rows.len());
    }

    #[test]
    fn the_detail_path_folds_home() {
        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(
                display_path(&format!("{home}/.agents/skills/x/SKILL.md")),
                "~/.agents/skills/x/SKILL.md"
            );
        }
        assert_eq!(
            display_path("/opt/skills/x/SKILL.md"),
            "/opt/skills/x/SKILL.md"
        );
    }

    #[test]
    fn rows_group_ok_then_shadowed_then_invalid() {
        // The closing assertion pins the English root label: hold the
        // locale lock and pin the locale so a switching test can't flip it.
        let _guard = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        let listing = SkillListing {
            skills: vec![entry("grill", SkillRoot::Project)],
            shadowed: vec![ShadowedSkillEntry {
                name: "grill".into(),
                file: "/holt/grill/SKILL.md".into(),
                root: SkillRoot::Holt,
                shadowed_by: SkillRoot::Project,
            }],
            invalid: vec![InvalidSkillEntry {
                file: "/repo/.agents/skills/draft/SKILL.md".into(),
                root: SkillRoot::Project,
                name: None,
                message: "description is required".into(),
            }],
        };
        let rows = skill_rows(&listing);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name(), "grill");
        assert_eq!(rows[1].name(), "grill");
        assert_eq!(rows[1].root(), SkillRoot::Holt);
        // A nameless invalid entry falls back to its file's basename.
        assert_eq!(rows[2].name(), "SKILL.md");
        assert_eq!(root_label(rows[0].root()), "project");
    }
}
