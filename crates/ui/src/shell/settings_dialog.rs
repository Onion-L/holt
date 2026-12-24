//! Settings as a large dialog over the current window: the conversation and
//! sidebar stay mounted behind a scrim, and the dialog carries its own
//! section navigation.

use super::*;
use crate::i18n::t;

/// The settings nav row's display name, projected onto this group's catalog
/// keys by section identity — the enum's own `label` stays the English
/// identity string (element ids and other surfaces read it).
fn settings_nav_label(section: SettingsSection) -> std::borrow::Cow<'static, str> {
    match section {
        SettingsSection::Providers => t!("sidebar_spaces.settings_nav.providers"),
        SettingsSection::Appearance => t!("sidebar_spaces.settings_nav.appearance"),
        SettingsSection::Shortcuts => t!("sidebar_spaces.settings_nav.shortcuts"),
        SettingsSection::Skills => t!("sidebar_spaces.settings_nav.skills"),
        SettingsSection::Mcp => t!("sidebar_spaces.settings_nav.mcp"),
        SettingsSection::General => t!("sidebar_spaces.settings_nav.general"),
        SettingsSection::Archived => t!("sidebar_spaces.settings_nav.archived"),
    }
}

/// Target share of the window width. The previous near-full-window card
/// read as a second page; this leaves the conversation visible on both
/// sides, closer to the Antigravity overlay proportions.
const SETTINGS_DIALOG_WIDTH_FRACTION: f32 = 0.70;
/// Floor so Appearance previews and settings rows stay usable when 70% of
/// a minimum window would crush the content column.
const SETTINGS_DIALOG_MIN_WIDTH: f32 = 720.0;
/// Vertical inset kept from the previous dialog: height stays close to
/// the window while the width narrows.
const SETTINGS_DIALOG_HEIGHT_MARGIN: f32 = 56.0;
/// Section nav as a share of the dialog width — about one fifth, a little
/// wider than the old 220px column on the near-full-window card.
const SETTINGS_NAV_FRACTION: f32 = 0.20;
/// "Archived sessions" plus its icon needs this much room.
const SETTINGS_NAV_MIN: f32 = 176.0;
/// Deferred stacking: above Chat Controls (3), below nested settings
/// modals (5) and notices (6).
const SETTINGS_DIALOG_PRIORITY: usize = 4;

pub(super) fn settings_dialog_size(viewport: gpui::Size<Pixels>) -> gpui::Size<Pixels> {
    let width = f32::from(viewport.width);
    let height = f32::from(viewport.height);
    let max_width = (width - 48.0).max(560.0).min(width - 16.0);
    let dialog_width = (width * SETTINGS_DIALOG_WIDTH_FRACTION)
        .max(SETTINGS_DIALOG_MIN_WIDTH.min(max_width))
        .min(max_width);
    let v_margin = SETTINGS_DIALOG_HEIGHT_MARGIN.min(height * 0.07).max(24.0);
    gpui::size(
        px(dialog_width),
        px((height - v_margin * 2.0).max(400.0).min(height - 16.0)),
    )
}

pub(super) fn settings_nav_width(dialog_width: f32) -> f32 {
    (dialog_width * SETTINGS_NAV_FRACTION)
        .max(SETTINGS_NAV_MIN)
        .min(dialog_width * 0.28)
}

impl Shell {
    pub(super) fn settings_open(&self) -> bool {
        self.settings_section.is_some()
    }

    /// Drop the overlay without touching route history. Nested MCP
    /// authorization belongs to the visit, so leaving the MCP section (or
    /// closing the dialog) releases that page on the next frame.
    pub(super) fn dismiss_settings_overlay(&mut self, cx: &mut Context<Self>) {
        if self.settings_section.is_none() {
            return;
        }
        if let Some(page) = self.providers_page.as_ref() {
            page.update(cx, |page, cx| page.clear_revealed(cx));
        }
        self.settings_section = None;
        self.settings_focus_pending = false;
        self.mcp_page = None;
        self.mcp_sub = None;
    }

    fn settings_nav_icon(item: SettingsSection) -> &'static str {
        match item {
            SettingsSection::Providers => icons::KEY_MINIMALISTIC,
            SettingsSection::Appearance => icons::TUNING,
            SettingsSection::Shortcuts => icons::KEYBOARD,
            SettingsSection::Skills => icons::WIDGET,
            SettingsSection::Mcp => icons::CUBE,
            SettingsSection::General => icons::SETTINGS_MINIMALISTIC,
            SettingsSection::Archived => icons::ARCHIVE_MINIMALISTIC,
        }
    }

    pub(super) fn render_settings_dialog(
        &mut self,
        viewport: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let section = self.settings_section?;
        if std::mem::take(&mut self.settings_focus_pending) {
            window.focus(&self.settings_dialog_focus, cx);
        }
        let theme = Theme::of(cx).clone();
        let size = settings_dialog_size(viewport);
        let outlet = self.settings_outlet(section, cx);
        let nav = self.render_settings_nav(section, f32::from(size.width), &theme, cx);
        let close_hover = theme.glass_hover();
        let card = div()
            .id("settings-dialog")
            .debug_selector(|| "settings-dialog".into())
            .track_focus(&self.settings_dialog_focus)
            .w(size.width)
            .h(size.height)
            .rounded(px(16.0))
            .bg(theme.bg)
            .border_1()
            .border_color(theme.border)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_row()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_settings(cx);
            }))
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    this.close_settings(cx);
                    cx.stop_propagation();
                }
            }))
            .child(nav)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_none()
                            .h(px(44.0))
                            .px(px(12.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .child(
                                div()
                                    .id("settings-dialog-close")
                                    .debug_selector(|| "settings-dialog-close".into())
                                    .size(px(28.0))
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(close_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_settings(cx);
                                    }))
                                    .child(
                                        icon(icons::CLOSE)
                                            .size(px(14.0))
                                            .text_color(theme.text_muted),
                                    ),
                            ),
                    )
                    .child(div().flex_1().min_h_0().child(outlet)),
            )
            .into_any_element();
        let card = crate::layer::glass_layer(card).into_any_element();
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(gpui::point(px(0.0), px(0.0)))
                    .child(
                        div()
                            .id("settings-dialog-scrim")
                            .occlude()
                            .w(viewport.width)
                            .h(viewport.height)
                            .bg(popover::scrim_alpha(0.6))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(motion::dialog_in("settings-dialog-in", div().child(card))),
                    ),
            )
            .priority(SETTINGS_DIALOG_PRIORITY)
            .into_any_element(),
        )
    }

    /// Settings dialog navigation: icon section rows styled like the old
    /// settings sidebar, without a Back row — close lives on the dialog.
    pub(super) fn render_settings_nav(
        &mut self,
        section: SettingsSection,
        dialog_width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id("settings-dialog-nav")
            .debug_selector(|| "settings-dialog-nav".into())
            .w(px(settings_nav_width(dialog_width)))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(crate::theme::wash(0.05))
            .border_r_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .px(px(Theme::SPACE_SM))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(Theme::SPACE_SM))
                            .pt(px(16.0))
                            .pb(px(8.0))
                            .text_size(crate::typography::ui_rems(11.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted.opacity(0.6))
                            .child(t!("sidebar_spaces.sidebar.settings")),
                    )
                    .child(div().flex().flex_col().gap(px(2.0)).children(
                        SettingsSection::ALL.into_iter().map(|item| {
                            let selected = item == section;
                            div()
                                .id(SharedString::from(format!("settings-nav-{}", item.slug())))
                                .debug_selector(move || format!("settings-nav-{}", item.slug()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .rounded(px(8.0))
                                .px(px(Theme::SPACE_SM))
                                .py(px(6.0))
                                .text_size(crate::typography::ui_rems(13.0))
                                .when(selected, |el| {
                                    el.bg(crate::theme::glass_selected_bg())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                })
                                .text_color(if selected {
                                    theme.text
                                } else {
                                    theme.text_muted
                                })
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.open_settings(item, cx)),
                                )
                                .child(
                                    icon(Self::settings_nav_icon(item))
                                        .size(px(16.0))
                                        .text_color(theme.text_muted),
                                )
                                .child(settings_nav_label(item))
                        }),
                    )),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_dialog_uses_about_seventy_percent_of_the_default_window() {
        let size = settings_dialog_size(gpui::size(px(1320.0), px(880.0)));
        let width = f32::from(size.width);
        let height = f32::from(size.height);
        assert!((width - 1320.0 * 0.70).abs() < 1.0, "width {width}");
        assert!(height > 740.0);
        assert!(height < 880.0 - 80.0);
        let nav = settings_nav_width(width);
        assert!(
            (nav / width - 0.20).abs() < 0.01,
            "nav share {}",
            nav / width
        );
    }

    #[test]
    fn settings_dialog_stays_usable_on_the_minimum_window() {
        let size = settings_dialog_size(gpui::size(px(900.0), px(600.0)));
        let width = f32::from(size.width);
        let height = f32::from(size.height);
        assert!(width <= 900.0 - 48.0);
        assert!(height <= 600.0 - 48.0);
        assert!(width >= 720.0);
        assert!(height >= 400.0);
        let nav = settings_nav_width(width);
        assert!(nav >= SETTINGS_NAV_MIN);
        assert!(width - nav >= 500.0, "content column {}", width - nav);
    }
}
