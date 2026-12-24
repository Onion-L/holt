//! The Skills settings page: a master-detail surface over every catalog
//! entry across the three skill roots. The left column groups the catalog
//! (personal, project, holt) behind a name/description filter, each row
//! carrying its mode menu; the right pane shows the selected skill's
//! root, mode, path, description, and instructions body. Placement is
//! still the only way IN (a skill becomes available by being placed in a
//! root), but a disabled skill hides from the `/` menu and a `$` mention
//! naming it is refused at submit (ADR-skill-invocation-is-an-inline-mention).
//! Manual-only and disabled skills both stay out of automatic advertisement;
//! the disabled set persists in `ui-settings.json` for invocation policy and
//! is mirrored into the engine's `SaveSkillSettings` context filter. The
//! manual-only set persists engine-side through the same record.

use std::borrow::Cow;
use std::rc::Rc;

use gpui::{
    AnyElement, Context, Entity, IntoElement, Render, SharedString, Subscription, Task, Window,
    div, prelude::*, px,
};
use holt_proto::{
    InvalidSkillEntry, ShadowedSkillEntry, SkillEntry, SkillListing, SkillRoot, SkillSettingsState,
};
use holt_rpc::{RpcClient, methods};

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

/// The mode trigger's fixed width, so a column of them keeps their chevrons
/// lined up. Sized for the longest label with room to spare.
const MODE_TRIGGER_WIDTH: f32 = 144.0;
/// The mode menu's width: a label and one line of explanation per option.
const MODE_MENU_WIDTH: f32 = 320.0;
/// The mode menu's owner key for the detail header's trigger (a list row's
/// is its skill's file).
const DETAIL_MENU: &str = "detail";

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

/// Mirror the UI's disabled invocation policy into the engine's prompt
/// filter. Called at engine attachment so installations with an existing
/// `disabledSkills` list stop advertising those skills before the next Turn.
/// Older engines without the settings RPC keep their prior behavior.
pub(crate) async fn sync_disabled_skills(client: &RpcClient, disabled: Vec<String>) {
    let Ok(value) = client
        .call(methods::GET_SKILL_SETTINGS, serde_json::json!({}))
        .await
    else {
        return;
    };
    let Ok(mut state) = serde_json::from_value::<SkillSettingsState>(value) else {
        return;
    };
    if state.settings.disabled_skills == disabled {
        return;
    }
    state.settings.disabled_skills = disabled;
    let Ok(params) = serde_json::to_value(state.settings) else {
        return;
    };
    let _ = client.call(methods::SAVE_SKILL_SETTINGS, params).await;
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
/// no context until used; Disabled — never advertised, hidden from the `/`
/// menu and refused at submit. A frontmatter `disable-model-invocation` pins
/// the file's ManualOnly: the pinned skill's menu offers ManualOnly and
/// Disabled only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillMode {
    Auto,
    ManualOnly,
    Disabled,
}

impl SkillMode {
    /// The menu's order, top to bottom.
    const ALL: [Self; 3] = [Self::Auto, Self::ManualOnly, Self::Disabled];

    /// The mode's last segment in an option's element id.
    fn slug(self) -> &'static str {
        match self {
            SkillMode::Auto => "auto",
            SkillMode::ManualOnly => "manual-only",
            SkillMode::Disabled => "disabled",
        }
    }

    fn label(self) -> Cow<'static, str> {
        match self {
            SkillMode::Auto => t!("settings_providers_usage.skills.mode_auto"),
            SkillMode::ManualOnly => t!("settings_providers_usage.skills.status_manual_only"),
            SkillMode::Disabled => t!("settings_providers_usage.skills.mode_disabled"),
        }
    }

    /// The line under the label in the menu, saying what the mode does.
    fn hint(self) -> Cow<'static, str> {
        match self {
            SkillMode::Auto => t!("settings_providers_usage.skills.mode_auto_hint"),
            SkillMode::ManualOnly => t!("settings_providers_usage.skills.mode_manual_only_hint"),
            SkillMode::Disabled => t!("settings_providers_usage.skills.mode_disabled_hint"),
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
    /// The open mode menu and the trigger that owns it — a skill's file for
    /// a list row, [`DETAIL_MENU`] for the detail header. One at a time:
    /// opening a trigger switches menus.
    mode_menu: popover::Popup<String>,
    /// The filter field above the list.
    filter: Entity<ComposerInput>,
    _filter_events: Subscription,
    query: String,
    /// The detail pane's skill, keyed by its source file.
    selected: Option<String>,
    /// The list's scroll position, so a reload or a detail switch keeps it.
    list_scroll: gpui::ScrollHandle,
    /// The detail pane's scroll position and its text selection surface.
    detail_scroll: gpui::ScrollHandle,
    detail_selection: Rc<crate::markdown::selection::SelectionSurface>,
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
            mode_menu: popover::Popup::default(),
            filter,
            _filter_events: filter_events,
            query: String::new(),
            selected: None,
            list_scroll: gpui::ScrollHandle::new(),
            detail_scroll: gpui::ScrollHandle::new(),
            detail_selection: crate::markdown::selection::SelectionSurface::new(cx),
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

    /// Move one skill to `mode`: both disabled and manual-only stay out of
    /// the engine's advertisement block. Disabled also hides from the `/`
    /// menu and refuses `$` submission; manual-only keeps both invocation
    /// paths. The UI disabled set is mirrored into the engine settings save.
    fn set_mode(&mut self, name: String, mode: SkillMode, cx: &mut Context<Self>) {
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
        self.save_engine_settings(manual_only, cx);
        cx.notify();
    }

    /// Persist both mode lists through the engine; the reply's normalized
    /// manual-only list becomes the page's truth. A failure leaves the
    /// optimistic view in place — the next load re-syncs it.
    fn save_engine_settings(&mut self, manual_only: Vec<String>, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.manual_only = manual_only.clone();
        let disabled = settings::current(cx).disabled_skills.clone();
        let params = serde_json::json!({
            "manualOnlySkills": manual_only,
            "disabledSkills": disabled,
        });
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

    /// Close the open mode menu (its exit animation, then the popup reaps).
    fn close_mode_menu(&mut self, cx: &mut Context<Self>) {
        if self.mode_menu.begin_close() {
            popover::reap_popup(cx, |page| &mut page.mode_menu);
        }
    }

    /// A mode trigger's click. The press that dismissed this trigger's own
    /// menu already began closing it (the card's `on_mouse_down_out` runs
    /// before the click), so that click leaves it closed; any other click
    /// opens this trigger's menu in place of whichever was open.
    fn toggle_mode_menu(&mut self, owner: SharedString, cx: &mut Context<Self>) {
        if self.mode_menu.take_press_was_open() {
            self.close_mode_menu(cx);
        } else {
            self.mode_menu.open(owner.to_string());
        }
        cx.notify();
    }

    /// One skill's mode as a pull-down: the trigger names the current mode,
    /// and the menu under it offers each reachable mode with a line on what
    /// it does and a check on the current one. `owner` tells the page's one
    /// open menu which trigger is its own and keys the element ids.
    fn mode_picker(
        &self,
        owner: &str,
        name: &str,
        mode: SkillMode,
        pinned: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let options = SkillMode::ALL
            .into_iter()
            // A file-pinned skill cannot reach Auto: the frontmatter always
            // holds its advertisement back. The note under the menu says so.
            .filter(|option| !pinned || *option != SkillMode::Auto)
            .map(|option| {
                let slug = option.slug();
                let option_id: SharedString = format!("skill-mode-option-{owner}-{slug}").into();
                let debug_id = option_id.clone();
                let current = option == mode;
                let pick_name = name.to_string();
                popover::menu_row(theme, current, format!("skill-mode-option-{owner}-{slug}"))
                    .id(option_id)
                    .debug_selector(move || debug_id.to_string())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        cx.stop_propagation();
                        page.close_mode_menu(cx);
                        page.set_mode(pick_name.clone(), option, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(div().truncate().child(option.label()))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(crate::typography::ui_rems(11.5))
                                    .text_color(theme.text_muted)
                                    .child(option.hint()),
                            ),
                    )
                    .when(current, |row| {
                        row.child(
                            crate::icons::icon(crate::icons::CHECK)
                                .size(px(14.0))
                                .text_color(theme.accent),
                        )
                    })
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let menu = popover::popover_card(theme)
            .id(SharedString::from(format!("skill-mode-menu-{owner}")))
            .w(px(MODE_MENU_WIDTH))
            .on_mouse_down_out(cx.listener(|page, _, _, cx| page.close_mode_menu(cx)))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(options)
            .when(pinned, |menu| {
                menu.child(popover::menu_separator()).child(
                    div()
                        .px(px(8.0))
                        .pb(px(4.0))
                        .text_size(crate::typography::ui_rems(11.5))
                        .text_color(theme.text_faint)
                        .child(t!("settings_providers_usage.skills.mode_pinned_hint")),
                )
            })
            .into_any_element();
        // The menu stays mounted through its exit animation, so `get` — not
        // `is_open` — decides whether this trigger still renders it.
        let mounted = self
            .mode_menu
            .get()
            .is_some_and(|open| open.as_str() == owner);
        let open = mounted && self.mode_menu.is_open();
        let closing = self.mode_menu.closing_since();
        let menu_id: SharedString = format!("skill-mode-menu-{owner}").into();
        let trigger_id: SharedString = format!("skill-mode-{owner}").into();
        let debug_id = trigger_id.clone();
        let press_key: SharedString = owner.to_string().into();
        let click_key = press_key.clone();
        widgets::dropdown_trigger(theme, MODE_TRIGGER_WIDTH, open)
            .id(trigger_id)
            .debug_selector(move || debug_id.to_string())
            .text_size(crate::typography::ui_rems(12.5))
            .text_color(theme.text_muted)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |page, _, _, _| {
                    page.mode_menu
                        .note_trigger_press_matching(|open| open.as_str() == press_key.as_str());
                }),
            )
            .on_click(cx.listener(move |page, _, _, cx| {
                cx.stop_propagation();
                page.toggle_mode_menu(click_key.clone(), cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(mode.label().into_owned()),
            )
            .child(
                crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            // Right-aligned to the trigger: a trailing control opens its
            // card leftward, over the list it belongs to.
            .when(mounted, move |trigger| {
                trigger.child(popover::anchored_menu_below_end_with_priority(
                    menu_id,
                    menu,
                    closing,
                    popover::ABOVE_SETTINGS_PRIORITY,
                ))
            })
            .into_any_element()
    }

    /// One list row: name over description, the mode menu trailing — or,
    /// for an entry that has no mode to pick, its status. The selected row
    /// wears the wash.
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
        let status: Option<(gpui::SharedString, gpui::Hsla)> = match row {
            SkillRow::Ok(_) => None,
            SkillRow::Shadowed(entry) => Some((
                t!(
                    "settings_providers_usage.skills.status_shadowed",
                    root = root_label(entry.shadowed_by)
                )
                .into(),
                theme.warning_muted.opacity(0.9),
            )),
            SkillRow::Invalid(_) => Some((
                t!("settings_providers_usage.skills.status_invalid").into(),
                theme.danger_muted.opacity(0.9),
            )),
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
            .when_some(status, |trailing, (label, color)| {
                trailing.child(
                    div()
                        .text_size(crate::typography::ui_rems(11.5))
                        .text_color(color)
                        .child(label),
                )
            });
        if let SkillRow::Ok(skill) = row {
            trailing = trailing.child(self.mode_picker(
                &file,
                &name,
                mode,
                skill.disable_model_invocation,
                theme,
                cx,
            ));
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
            );
        // An invocable skill picks its mode here; an entry with no mode to
        // pick wears its status instead.
        let status_label = |status: Cow<'static, str>| {
            div()
                .flex_none()
                .text_size(crate::typography::ui_rems(11.5))
                .text_color(theme.text_muted.opacity(0.7))
                .child(SharedString::from(status.into_owned()))
        };
        header = match row {
            SkillRow::Ok(skill) => header.child(self.mode_picker(
                DETAIL_MENU,
                &name,
                mode,
                skill.disable_model_invocation,
                theme,
                cx,
            )),
            SkillRow::Shadowed(_) => header.child(status_label(t!(
                "settings_providers_usage.skills.status_shadowed",
                root = ""
            ))),
            SkillRow::Invalid(_) => header.child(status_label(t!(
                "settings_providers_usage.skills.status_invalid"
            ))),
        };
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
                    let mut opts = crate::markdown::render::RenderOptions::settled(
                        SharedString::from(format!("skill-detail-{file}")),
                    );
                    opts.selection = Some(self.detail_selection.clone());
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
                                            .track_scroll(&self.detail_scroll)
                                            .on_mouse_down(gpui::MouseButton::Left, {
                                                let selection = self.detail_selection.clone();
                                                move |event: &gpui::MouseDownEvent,
                                                      _: &mut Window,
                                                      cx: &mut gpui::App| {
                                                    selection.note_press(event.position, cx);
                                                }
                                            })
                                            // FIRST child ⇒ paints first: starts the
                                            // selection surface's record of the frame
                                            // before the detail's text reports to it.
                                            .child(self.detail_selection.frame_start())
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
                                            )
                                            // After the detail's text:
                                            // publishes the frame's runs and
                                            // registers the pane
                                            // (markdown/selection.rs).
                                            .child(self.detail_selection.frame_end(
                                                self.detail_scroll.bounds(),
                                                crate::markdown::selection::scroll_content(
                                                    &self.detail_scroll,
                                                ),
                                            )),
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
        /// The stored engine settings: GET echoes them, SAVE overwrites them.
        manual_only: std::sync::Mutex<Vec<String>>,
        disabled: std::sync::Mutex<Vec<String>>,
    }

    impl FakeSkillsEngine {
        fn saved_manual_only(&self) -> Vec<String> {
            self.manual_only
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
        fn saved_disabled(&self) -> Vec<String> {
            self.disabled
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
                let disabled = self.saved_disabled();
                return holt_rpc::RpcReply::value(&serde_json::json!({
                    "settings": { "manualOnlySkills": list, "disabledSkills": disabled },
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
                let mut disabled: Vec<String> = params
                    .get("disabledSkills")
                    .and_then(serde_json::Value::as_array)
                    .map(|names| {
                        names
                            .iter()
                            .filter_map(|value| value.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                disabled.sort();
                disabled.dedup();
                *self
                    .disabled
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = disabled.clone();
                return holt_rpc::RpcReply::value(&serde_json::json!({
                    "settings": { "manualOnlySkills": list, "disabledSkills": disabled },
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
            disabled: std::sync::Mutex::new(Vec::new()),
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

    /// Press a mode trigger and let its menu mount.
    fn open_mode_menu(visual: &mut gpui::VisualTestContext, trigger: &'static str) {
        let trigger = visual.debug_bounds(trigger).expect("the mode trigger");
        visual.simulate_click(trigger.center(), Default::default());
        visual.run_until_parked();
    }

    /// Press a mode option. The caller pumps whatever the pick saves.
    fn pick_mode(visual: &mut gpui::VisualTestContext, option: &'static str) {
        let option = visual.debug_bounds(option).expect("the mode option");
        visual.simulate_click(option.center(), Default::default());
        visual.run_until_parked();
    }

    /// Let a closing menu finish and unmount: its exit phase times off the
    /// wall clock while its reap timer rides the executor's, so both have to
    /// move past the exit span. A trigger pressed before that reads as
    /// "already mounted" and stays closed — the same as every popup here —
    /// so a test that reopens a menu settles first.
    fn settle_menu_exit(visual: &mut gpui::VisualTestContext) {
        std::thread::sleep(std::time::Duration::from_millis(150));
        visual
            .executor()
            .advance_clock(std::time::Duration::from_millis(150));
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.run_until_parked();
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

        // The row's mode menu. Opening it is not a row click — the selection
        // stays — and an unpinned skill is offered all three modes. A pick
        // saves straight away and closes the menu: manual-only writes the
        // engine-side record and leaves the disabled set alone; disabled
        // writes the disabled set and clears the record; auto clears both.
        filter.update(visual, |input, cx| input.set_text(String::new(), cx));
        pump(visual, &runtime);
        open_mode_menu(visual, "skill-mode-/roots/beta/SKILL.md");
        let selected = visual.read(|cx| page.read(cx).selected.clone());
        assert_eq!(
            selected.as_deref(),
            Some("/roots/beta/SKILL.md"),
            "opening the menu keeps the selection"
        );
        // The trigger sits at the row's trailing edge, and its menu opens
        // under it, inside the page.
        let row = visual
            .debug_bounds("skill-row-/roots/beta/SKILL.md")
            .unwrap();
        let trigger = visual
            .debug_bounds("skill-mode-/roots/beta/SKILL.md")
            .unwrap();
        assert!(
            trigger.right() <= row.right() && trigger.top() >= row.top(),
            "the trigger sits inside its row: {trigger:?} {row:?}"
        );
        let option = visual
            .debug_bounds("skill-mode-option-/roots/beta/SKILL.md-auto")
            .expect("an unpinned skill is offered auto");
        assert!(
            option.top() >= trigger.bottom(),
            "the menu opens under its trigger: {option:?} {trigger:?}"
        );
        let page_bounds = visual.debug_bounds("skills-page").unwrap();
        assert!(
            option.left() >= page_bounds.left() && option.right() <= page_bounds.right(),
            "the menu stays inside the page: {option:?} {page_bounds:?}"
        );
        assert!(
            visual
                .debug_bounds("skill-mode-option-/roots/beta/SKILL.md-manual-only")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("skill-mode-option-/roots/beta/SKILL.md-disabled")
                .is_some()
        );
        pick_mode(visual, "skill-mode-option-/roots/beta/SKILL.md-manual-only");
        pump(visual, &runtime);
        assert!(
            !visual.read(|cx| page.read(cx).mode_menu.is_open()),
            "the pick closes the menu"
        );
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(
            disabled.is_empty(),
            "manual-only is not disabled: {disabled:?}"
        );
        assert_eq!(engine.saved_manual_only(), vec!["beta".to_string()]);
        let manual_only = visual.read(|cx| page.read(cx).manual_only.clone());
        assert_eq!(manual_only, vec!["beta".to_string()]);

        settle_menu_exit(visual);
        open_mode_menu(visual, "skill-mode-/roots/beta/SKILL.md");
        pick_mode(visual, "skill-mode-option-/roots/beta/SKILL.md-disabled");
        pump(visual, &runtime);
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(disabled.iter().any(|name| name == "beta"), "{disabled:?}");
        assert!(engine.saved_manual_only().is_empty());
        assert_eq!(engine.saved_disabled(), vec!["beta".to_string()]);

        settle_menu_exit(visual);
        open_mode_menu(visual, "skill-mode-/roots/beta/SKILL.md");
        pick_mode(visual, "skill-mode-option-/roots/beta/SKILL.md-auto");
        pump(visual, &runtime);
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(disabled.is_empty(), "{disabled:?}");
        assert!(engine.saved_manual_only().is_empty());
        assert!(engine.saved_disabled().is_empty());
    }

    #[test]
    fn existing_disabled_skills_sync_without_erasing_manual_only() {
        let engine = std::sync::Arc::new(FakeSkillsEngine {
            listing: listing_json(),
            manual_only: std::sync::Mutex::new(vec!["tdd".into()]),
            disabled: std::sync::Mutex::new(Vec::new()),
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine.clone())
        };
        runtime.block_on(sync_disabled_skills(&client, vec!["beta".into()]));
        assert_eq!(engine.saved_manual_only(), vec!["tdd".to_string()]);
        assert_eq!(engine.saved_disabled(), vec!["beta".to_string()]);
    }

    /// A file-pinned skill (`disable-model-invocation`) gets no Auto in its
    /// mode menu — just the two it can reach — and the detail header carries
    /// the same picker. A press outside an open menu closes it, unmounts it,
    /// and picks nothing.
    #[gpui::test]
    fn a_pinned_skill_offers_two_modes_and_an_outside_press_closes(cx: &mut gpui::TestAppContext) {
        let mut listing = listing_json();
        listing["skills"][0]["disableModelInvocation"] = serde_json::json!(true);
        let (page, visual, engine, runtime, _dir) = skills_harness(cx, listing);
        pump(visual, &runtime);

        // Picking the pinned skill opens the detail pane, whose header
        // carries the mode picker.
        let alpha = visual
            .debug_bounds("skill-row-/roots/alpha/SKILL.md")
            .unwrap();
        visual.simulate_click(alpha.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("skills-detail-pane").is_some());

        open_mode_menu(visual, "skill-mode-detail");
        assert!(
            visual
                .debug_bounds("skill-mode-option-detail-auto")
                .is_none(),
            "a pinned skill cannot reach auto"
        );
        assert!(
            visual
                .debug_bounds("skill-mode-option-detail-manual-only")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("skill-mode-option-detail-disabled")
                .is_some()
        );

        // A press outside the card closes the menu and picks nothing.
        let outside =
            visual.debug_bounds("skills-page").unwrap().origin + gpui::point(px(16.0), px(16.0));
        visual.simulate_click(outside, Default::default());
        visual.run_until_parked();
        assert!(
            !visual.read(|cx| page.read(cx).mode_menu.is_open()),
            "the outside press closes the menu"
        );
        settle_menu_exit(visual);
        assert!(
            visual
                .debug_bounds("skill-mode-option-detail-disabled")
                .is_none(),
            "the closed menu leaves the tree"
        );
        assert!(engine.saved_manual_only().is_empty());
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(disabled.is_empty(), "{disabled:?}");

        // The two reachable modes still pick, from the row this time.
        open_mode_menu(visual, "skill-mode-/roots/alpha/SKILL.md");
        pick_mode(visual, "skill-mode-option-/roots/alpha/SKILL.md-disabled");
        pump(visual, &runtime);
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(disabled.iter().any(|name| name == "alpha"), "{disabled:?}");

        settle_menu_exit(visual);
        open_mode_menu(visual, "skill-mode-/roots/alpha/SKILL.md");
        pick_mode(
            visual,
            "skill-mode-option-/roots/alpha/SKILL.md-manual-only",
        );
        pump(visual, &runtime);
        let disabled = visual.read(|cx| crate::settings::current(cx).disabled_skills.clone());
        assert!(disabled.is_empty(), "{disabled:?}");
        assert_eq!(engine.saved_manual_only(), vec!["alpha".to_string()]);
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
    /// narrowest real settings area: the content column of the settings
    /// dialog on the 900px window minimum. There the header's filter still
    /// sits inside the margins.
    #[gpui::test]
    fn the_resting_page_keeps_the_shared_margins_at_the_narrowest_width(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_page, visual, _engine, runtime, _dir) = skills_harness(cx, listing_json());
        pump(visual, &runtime);
        let dialog = crate::shell::settings_dialog_size(gpui::size(px(900.0), px(600.0)));
        let content_width =
            f32::from(dialog.width) - crate::shell::settings_nav_width(f32::from(dialog.width));
        let content_height = f32::from(dialog.height) - crate::shell::SETTINGS_DIALOG_HEADER_HEIGHT;
        visual.simulate_resize(gpui::size(px(content_width), px(content_height)));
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
