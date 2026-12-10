//! How a Space is named and drawn in chrome.
//!
//! The Home space is engine-owned and never listed as a project
//! (ADR-home-space-for-project-less-chats), so wherever it would read as one —
//! the sidebar's group header and row label, the composer's project chip and
//! its picker row, the project filters — it wears the same vocabulary those
//! pickers give it: "No project", beside a dashed folder glyph that says the
//! folder exists but is not a project.

use gpui::SharedString;
use holt_proto::{HOME_SPACE_ID, Space};

use crate::i18n::t;
use crate::icons;

/// [`Space::display_name`], except the Home space reads "No project".
pub fn space_label(space: &Space) -> SharedString {
    space_label_for_id(&space.id, || space.display_name().to_string())
}

/// [`space_label`] for a bare space id: `fallback` supplies the name of a real
/// project. Endpoints without a space row (the dangling-id group) pass the
/// placeholder they render for those rows.
pub fn space_label_for_id(id: &str, fallback: impl FnOnce() -> String) -> SharedString {
    if id == HOME_SPACE_ID {
        t!("pickers_dialogs.space.no_project").into()
    } else {
        SharedString::from(fallback())
    }
}

/// The glyph beside [`space_label`]: a dashed folder for the Home space, the
/// ordinary folder for a project.
pub fn space_icon(id: &str) -> &'static str {
    if id == HOME_SPACE_ID {
        icons::FOLDER_DASHED
    } else {
        icons::FOLDER
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(id: &str, name: &str) -> Space {
        Space {
            id: id.into(),
            device_id: "device".into(),
            path: format!("/tmp/{id}"),
            name: Some(name.into()),
            git_detected: true,
            git_checked_at: None,
            checkout_id: None,
            created_at: chrono::Utc::now(),
        }
    }

    /// The Home space reads as "No project" wherever chrome names a project,
    /// and wears the dashed folder — the stored name/path never leak.
    #[test]
    fn the_home_space_reads_as_no_project() {
        let home = space(HOME_SPACE_ID, "Home");
        assert_eq!(space_label(&home), "No project");
        assert_eq!(
            space_label_for_id(HOME_SPACE_ID, || "unused".into()),
            "No project"
        );
        assert_eq!(space_icon(HOME_SPACE_ID), icons::FOLDER_DASHED);
    }

    /// A real project keeps its display name and the ordinary folder glyph.
    #[test]
    fn a_project_keeps_its_name_and_folder() {
        let project = space("space-1", "holt");
        assert_eq!(space_label(&project), "holt");
        assert_eq!(space_icon(&project.id), icons::FOLDER);
        assert_eq!(space_label_for_id("space-1", || "holt".into()), "holt");
    }
}
