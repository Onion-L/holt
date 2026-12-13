//! Embedded icon assets + the gpui [`AssetSource`] that serves them.
//!
//! The set mirrors the original holt's icon usage exactly:
//! - Most glyphs come from the **Solar Icons** set (Linear weight) by 480 Design,
//!   the same set the Electron app used via `@solar-icons/react`. Solar Icons is
//!   licensed under CC BY 4.0
//!   (<https://creativecommons.org/licenses/by/4.0/>);
//!   attribution: "Solar Icons by 480 Design".
//! - The terminal tab glyphs (`terminal`, `plus`, `close`) and the stop square
//!   are ports of the hand-drawn inline SVGs in holt's `terminal-panel.tsx` /
//!   `composer-actions.tsx`.
//! - The file-type icons under `icons/file/` are the **Material Icon Theme**
//!   by Material Extensions (PKief), MIT — the license text sits beside the
//!   assets, `assets/icons/file/LICENSE-MATERIAL-ICON-THEME.txt`. They are
//!   full-colour, so they render through `img` (at their 16px intrinsic size)
//!   rather than the tinted `svg` path; `crate::file_icons` picks one for a
//!   path.
//!
//! Icons render via [`icon`]: `icon(icons::PAPERCLIP).size(px(16.)).text_color(…)`.

use std::borrow::Cow;

use gpui::{
    AssetSource, Div, Hsla, ParentElement, Result, SharedString, Styled as _, Svg, div, px, svg,
};

/// Bundled fallback fonts gpui's svg renderer loads by path
/// (`svg_renderer::load_bundled_fonts`): they anchor generic font families
/// (`sans-serif`/`monospace`) when rasterizing SVG text — mermaid diagrams —
/// without depending on what the host system has installed.
const FONT_ASSET_PATHS: &[(&str, &[u8])] = &[
    (
        "fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf",
        include_bytes!("../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"),
    ),
    (
        "fonts/lilex/Lilex-Regular.ttf",
        include_bytes!("../assets/fonts/lilex/Lilex-Regular.ttf"),
    ),
];

const MCP_MARKS: &[(&str, &[u8])] = &[
    ("mcp/github.svg", include_bytes!("../assets/mcp/github.svg")),
    (
        "mcp/playwright.svg",
        include_bytes!("../assets/mcp/playwright.svg"),
    ),
    ("mcp/grep.png", include_bytes!("../assets/mcp/grep.png")),
    (
        "mcp/chrome-devtools.png",
        include_bytes!("../assets/mcp/chrome-devtools.png"),
    ),
    (
        "mcp/postman.png",
        include_bytes!("../assets/mcp/postman.png"),
    ),
    (
        "mcp/context7.png",
        include_bytes!("../assets/mcp/context7.png"),
    ),
    (
        "mcp/deepwiki.png",
        include_bytes!("../assets/mcp/deepwiki.png"),
    ),
    (
        "mcp/openai-docs.svg",
        include_bytes!("../assets/mcp/openai-docs.svg"),
    ),
    (
        "mcp/microsoft-learn.svg",
        include_bytes!("../assets/mcp/microsoft-learn.svg"),
    ),
    (
        "mcp/aws-knowledge.svg",
        include_bytes!("../assets/mcp/aws-knowledge.svg"),
    ),
    (
        "mcp/hugging-face.svg",
        include_bytes!("../assets/mcp/hugging-face.svg"),
    ),
    (
        "mcp/firecrawl.svg",
        include_bytes!("../assets/mcp/firecrawl.svg"),
    ),
    (
        "mcp/supabase.png",
        include_bytes!("../assets/mcp/supabase.png"),
    ),
    ("mcp/neon.png", include_bytes!("../assets/mcp/neon.png")),
    ("mcp/sentry.png", include_bytes!("../assets/mcp/sentry.png")),
    (
        "mcp/cloudflare.svg",
        include_bytes!("../assets/mcp/cloudflare.svg"),
    ),
    ("mcp/figma.svg", include_bytes!("../assets/mcp/figma.svg")),
    ("mcp/linear.png", include_bytes!("../assets/mcp/linear.png")),
    ("mcp/notion.svg", include_bytes!("../assets/mcp/notion.svg")),
];

fn load_embedded_asset(path: &str) -> Option<Cow<'static, [u8]>> {
    FONT_ASSET_PATHS
        .iter()
        .chain(MCP_MARKS)
        .find(|(asset_path, _)| *asset_path == path)
        .map(|(_, bytes)| Cow::Borrowed(*bytes))
}

macro_rules! provider_assets {
    ($(($const_name:ident, $path:literal)),+ $(,)?) => {
        $(pub const $const_name: &str = concat!("providers/", $path, ".svg");)+

        const PROVIDER_ASSET_PATHS: &[&str] = &[
            $(concat!("providers/", $path, ".svg")),+
        ];

        fn load_provider_asset(path: &str) -> Option<Cow<'static, [u8]>> {
            match path {
                $(concat!("providers/", $path, ".svg") => Some(Cow::Borrowed(
                    include_bytes!(concat!("../assets/providers/", $path, ".svg")).as_slice(),
                )),)+
                _ => None,
            }
        }
    };
}

provider_assets![
    (PROVIDER_ANT_LING, "ant-ling"),
    (PROVIDER_ANTHROPIC, "anthropic"),
    (PROVIDER_ANTHROPIC_DARK, "anthropic-dark"),
    (PROVIDER_ANTHROPIC_LIGHT, "anthropic-light"),
    (PROVIDER_BASETEN, "baseten"),
    (PROVIDER_CEREBRAS, "cerebras"),
    (PROVIDER_DEEPSEEK, "deepseek"),
    (PROVIDER_FIREWORKS, "fireworks"),
    (PROVIDER_GITHUB_COPILOT, "github-copilot"),
    (PROVIDER_GOOGLE, "google"),
    (PROVIDER_GROQ, "groq"),
    (PROVIDER_HUGGINGFACE, "huggingface"),
    (PROVIDER_KIMI_CODING, "kimi-coding"),
    (PROVIDER_MINIMAX, "minimax"),
    (PROVIDER_MINIMAX_DARK, "minimax-dark"),
    (PROVIDER_MINIMAX_LIGHT, "minimax-light"),
    (PROVIDER_MISTRAL, "mistral"),
    (PROVIDER_MOONSHOTAI, "moonshotai"),
    (PROVIDER_NVIDIA, "nvidia"),
    (PROVIDER_OPENAI, "openai"),
    (PROVIDER_OPENAI_LIGHT, "openai-light"),
    (PROVIDER_OPENCODE, "opencode"),
    (PROVIDER_OPENCODE_DARK, "opencode-dark"),
    (PROVIDER_OPENCODE_LIGHT, "opencode-light"),
    (PROVIDER_OPENROUTER, "openrouter"),
    (PROVIDER_QWEN, "qwen"),
    (PROVIDER_TOGETHER, "together"),
    (PROVIDER_VERCEL_AI_GATEWAY, "vercel-ai-gateway"),
    (PROVIDER_XAI, "xai"),
    (PROVIDER_XIAOMI, "xiaomi"),
    (PROVIDER_ZAI, "zai"),
];

macro_rules! app_assets {
    ($(($const_name:ident, $path:literal)),+ $(,)?) => {
        $(pub const $const_name: &str = concat!("apps/", $path, ".png");)+

        const APP_ASSET_PATHS: &[&str] = &[
            $(concat!("apps/", $path, ".png")),+
        ];

        fn load_app_asset(path: &str) -> Option<Cow<'static, [u8]>> {
            match path {
                $(concat!("apps/", $path, ".png") => Some(Cow::Borrowed(
                    include_bytes!(concat!("../assets/apps/", $path, ".png")).as_slice(),
                )),)+
                _ => None,
            }
        }
    };
}

// Full-colour brand marks for the titlebar's "open with" picker, rendered
// via `img` (not the tinted SVG path). finder/vscode come from the holt
// renderer assets; pycharm/terminal/ghostty are extracted from the installed
// .app bundles; cursor/zed ship per-appearance variants (`-dark` = light
// glyph for dark surfaces, matching the provider icon convention).
app_assets![
    (APP_CURSOR_DARK, "cursor-dark"),
    (APP_CURSOR_LIGHT, "cursor-light"),
    (APP_FINDER, "finder"),
    (APP_GHOSTTY, "ghostty"),
    (APP_PYCHARM, "pycharm"),
    (APP_TERMINAL, "terminal"),
    (APP_VSCODE, "vscode"),
    (APP_ZED_DARK, "zed-dark"),
    (APP_ZED_LIGHT, "zed-light"),
];

macro_rules! icon_assets {
    ($(($const_name:ident, $path:literal)),+ $(,)?) => {
        $(pub const $const_name: &str = concat!("icons/", $path, ".svg");)+

        /// Serves the embedded icons to gpui's SVG renderer.
        pub struct Assets;

        impl AssetSource for Assets {
            fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
                Ok(match path {
                    $(concat!("icons/", $path, ".svg") => Some(Cow::Borrowed(
                        include_bytes!(concat!("../assets/icons/", $path, ".svg")).as_slice(),
                    )),)+
                    _ => load_embedded_asset(path)
                        .or_else(|| load_provider_asset(path))
                        .or_else(|| crate::provider_logos::load_svg_asset(path))
                        .or_else(|| load_app_asset(path)),
                })
            }

            fn list(&self, path: &str) -> Result<Vec<SharedString>> {
                let all = [$(concat!("icons/", $path, ".svg")),+];
                Ok(all
                    .iter()
                    .copied()
                    .chain(FONT_ASSET_PATHS.iter().map(|(asset_path, _)| *asset_path))
                    .chain(MCP_MARKS.iter().map(|(asset_path, _)| *asset_path))
                    .chain(PROVIDER_ASSET_PATHS.iter().copied())
                    .chain(APP_ASSET_PATHS.iter().copied())
                    .filter(|p| p.starts_with(path))
                    .map(SharedString::from)
                    .collect())
            }
        }
    };
}

icon_assets![
    // Solar Icons (Linear), CC BY 4.0 — 480 Design.
    (MONITOR, "monitor"),
    (LAPTOP, "laptop"),
    (PEN_NEW_SQUARE, "pen-new-square"),
    (SORT, "sort"),
    (SORT_VERTICAL, "sort-vertical"),
    // Horizontal three-dot menu trigger — drawn for the space rows' hover
    // affordance (the embedded set has no menu-dots glyph).
    (MENU_DOTS, "menu-dots"),
    // Six-dot drag grip for pending queue rows.
    (DRAG_HANDLE, "drag-handle"),
    // Pushpin in the same linear style — the session rows' Pinned marker
    // and menu row (the set has no pin glyph).
    (PIN, "pin"),
    (CLOCK_CIRCLE, "clock-circle"),
    // Context checkpoint glyph in the same linear style.
    (CONTEXT_COMPACT, "context-compact"),
    (CALENDAR, "calendar"),
    (LIST, "list"),
    (FOLDER_WITH_FILES, "folder-with-files"),
    (FOLDER, "folder"),
    // The same folder drawn dashed (Solar Linear weight, dashed stroke) —
    // the Home space's glyph: a project-less chat has a folder, but it is
    // not a project (ADR-home-space-for-project-less-chats).
    (FOLDER_DASHED, "folder-dashed"),
    // Hand-drawn git-branch glyph in the Solar Linear style (like the
    // terminal/plus/return ports) — the set has no branch icon.
    (GIT_BRANCH, "git-branch"),
    // Provider-neutral pull-request glyph, drawn in the same linear family.
    (PULL_REQUEST, "pull-request"),
    // Compact history-ref glyphs, drawn in the same linear style.
    (CLOUD, "cloud"),
    (TAG, "tag"),
    (PROGRAMMING_OUTLINE, "programming-outline"),
    (KEY_MINIMALISTIC, "key-minimalistic"),
    (KEYBOARD, "keyboard"),
    (ARROW_LEFT, "arrow-left"),
    (ARROW_RIGHT, "arrow-right"),
    (ARROW_UP, "arrow-up"),
    // arrow-up mirrored (like the sidebar flip) — the Solar Linear set here
    // has no plain arrow-down.
    (ARROW_DOWN, "arrow-down"),
    // arrow-up rotated 45° — the "opens elsewhere" glyph on spawn chips;
    // the set has no diagonal arrow.
    (ARROW_UP_RIGHT, "arrow-up-right"),
    // Hand-drawn return/enter arrow in the Solar Linear style (like the
    // terminal/plus/close ports) — the set has no return glyph.
    (RETURN, "return"),
    (ALT_ARROW_DOWN, "alt-arrow-down"),
    // alt-arrow-down mirrored — the goal card's collapse affordance.
    (ALT_ARROW_UP, "alt-arrow-up"),
    // Hand-drawn expand/maximize arrows in the Solar Linear style (like the
    // terminal/plus/return ports) — the set has no expand glyph.
    (EXPAND_ARROWS, "expand-arrows"),
    // Inward-pointing companion used to restore an expanded pane.
    (COLLAPSE_ARROWS, "collapse-arrows"),
    // Hand-drawn fold-all chevrons, drawn as a family with EXPAND_ARROWS
    // (same stroke, caps, 90° joints) — Solar has no unfold-less either.
    (FOLD_VERTICAL, "fold-vertical"),
    // The changes pane's unified/split toggle: a rounded frame halved by a
    // centre rule (Solar Linear weight).
    (SPLIT_COLUMNS, "split-columns"),
    (ALT_ARROW_LEFT, "alt-arrow-left"),
    (ALT_ARROW_RIGHT, "alt-arrow-right"),
    (CARET_RIGHT, "caret-right"),
    (CARET_DOWN, "caret-down"),
    (WRENCH, "wrench"),
    (SYSTEM_PROMPT, "system-prompt"),
    (CHAT_TURNS, "chat-turns"),
    (SMARTPHONE, "smartphone"),
    (ARCHIVE_UP_MINIMALISTIC, "archive-up-minimalistic"),
    (DOWNLOAD_MINIMALISTIC, "download-minimalistic"),
    (REFRESH, "refresh"),
    (UNDO_LEFT_ROUND, "undo-left-round"),
    (RESTART, "restart"),
    (ADD_CIRCLE, "add-circle"),
    (TUNING, "tuning"),
    (PAPERCLIP, "paperclip"),
    (PEN, "pen"),
    (ARCHIVE_MINIMALISTIC, "archive-minimalistic"),
    (TRASH_BIN_MINIMALISTIC, "trash-bin-minimalistic"),
    (SETTINGS_MINIMALISTIC, "settings-minimalistic"),
    (LOGOUT_2, "logout-2"),
    (MAGNIFER, "magnifer"),
    (COMMAND, "command"),
    (DOCUMENT, "document"),
    (DOCUMENT_ADD, "document-add"),
    (GLOBAL, "global"),
    (CHECKLIST, "checklist"),
    // Concentric rings and a center dot — the goal surface's glyph
    // (ADR-goal-mode-verified-loop-at-turn-settle): the arming message's inline chip and the goal card.
    (TARGET, "target"),
    (WIDGET, "widget"),
    // Baseline + three column bars, same linear family — the Usage
    // settings page's sidebar glyph.
    (CHART_COLUMN, "chart-column"),
    // Hand-drawn isometric cube in the Solar Linear style (like the
    // terminal/plus/return ports; the embedded set has no cube/box glyph).
    // The skill chip's identity glyph.
    (CUBE, "cube"),
    // Hand-drawn file-tree glyph (spine + indented rows) in the same linear
    // family — the File sidebar's toggle.
    (TREE_SIDEBAR, "tree-sidebar"),
    // Hand-drawn scissors and clipboard-with-arrow in the Solar Linear style
    // (the embedded set has neither) — the File tree's cut/paste rows.
    (SCISSORS_CUT, "scissors-cut"),
    (CLIPBOARD_PASTE, "clipboard-paste"),
    (WIFI_OFF, "wifi-off"),
    (CLOSE_CIRCLE, "close-circle"),
    // Hand-drawn info glyph in the Solar Linear style (like the terminal/
    // plus/return ports) — the embedded set has no info-circle.
    (INFO_CIRCLE, "info-circle"),
    (DANGER_CIRCLE, "danger-circle"),
    (DANGER_TRIANGLE, "danger-triangle"),
    (CHAT_ROUND_LINE, "chat-round-line"),
    // Inbox tray — the titlebar nav menu's Chat manager row.
    (INBOX, "inbox"),
    // Hand-drawn bot head (antenna + eyes + ears) in the Solar Linear style
    // — the embedded set has no bot/robot glyph. Subagent tabs.
    (BOT, "bot"),
    // Hand-drawn bell + speaker in the Solar Linear style (like the terminal/
    // plus/return ports) — the embedded set has neither.
    (BELL, "bell"),
    (VOLUME_LOUD, "volume-loud"),
    // Hand-drawn holt glyphs (terminal-panel.tsx / composer-actions.tsx /
    // menu-check.tsx / logo.tsx).
    (TERMINAL, "terminal"),
    (BACKGROUND_TASKS, "background-tasks"),
    (PLUS, "plus"),
    // plus without its upright, and a ticked crosshair — the
    // workflow canvas's zoom-out and reset-view controls (the set has neither).
    (MINUS, "minus"),
    (RECENTER, "recenter"),
    (CLOSE, "close"),
    // Hand-drawn Linux caption glyphs (minimize dash, maximize square,
    // restore stacked squares) in the same style as `close` — drawn for the
    // client-side-decoration window controls; no system glyph font exists on
    // Linux the way Segoe Fluent Icons does on Windows.
    (WINDOW_MINIMIZE, "window-minimize"),
    (WINDOW_MAXIMIZE, "window-maximize"),
    (WINDOW_RESTORE, "window-restore"),
    // Hand-drawn hard-drive + home glyphs in the Solar Linear style (like the
    // terminal/plus/return ports) — drawn for the add-space palette's
    // Locations rail; the set has neither.
    (HARD_DRIVE, "hard-drive"),
    (HOME, "home"),
    (STOP, "stop"),
    (PLAY, "play"),
    (PAUSE, "pause"),
    (CHECK, "check"),
    (COPY, "copy"),
    // Hand-drawn eye glyphs in the Solar Linear style (like the terminal/
    // plus/close ports) — the embedded set has neither. The slashed variant
    // marks the currently-visible state of a secret input's toggle.
    (EYE, "eye"),
    (EYE_SLASH, "eye-slash"),
    // Hand-drawn shield + open-lock glyphs in the Solar Linear style (like
    // the terminal/plus/return ports) — the embedded set has neither. The
    // permission-mode tier marks (ADR-permission-modes-gate-mutations-no-os-sandbox).
    (SHIELD, "shield"),
    (LOCK_OPEN, "lock-open"),
    // Global navigation rail glyphs.
    (NAVIGATION_CHART, "navigation-chart"),
    // File-type icons (crate::file_icons): Material Icon Theme, MIT. Full-
    // colour, so they render through `img`, not the tinted `svg` path.
    (FILE_AUDIO, "file/audio"),
    (FILE_BUN, "file/bun"),
    (FILE_C, "file/c"),
    (FILE_CMAKE, "file/cmake"),
    (FILE_CPP, "file/cpp"),
    (FILE_CSS, "file/css"),
    (FILE_DART, "file/dart"),
    (FILE_DATABASE, "file/database"),
    (FILE_DEFAULT, "file/default"),
    (FILE_DOCKER, "file/docker"),
    (FILE_EDITORCONFIG, "file/editorconfig"),
    (FILE_ELIXIR, "file/elixir"),
    (FILE_FONT, "file/font"),
    (FILE_GIT, "file/git"),
    (FILE_GO, "file/go"),
    (FILE_GRAPHQL, "file/graphql"),
    (FILE_HASKELL, "file/haskell"),
    (FILE_HTML, "file/html"),
    (FILE_IMAGE, "file/image"),
    (FILE_JAVA, "file/java"),
    (FILE_JAVASCRIPT, "file/javascript"),
    (FILE_JSON, "file/json"),
    (FILE_KOTLIN, "file/kotlin"),
    (FILE_LESS, "file/less"),
    (FILE_LICENSE, "file/license"),
    (FILE_LOCK, "file/lock"),
    (FILE_LUA, "file/lua"),
    (FILE_MAKEFILE, "file/makefile"),
    (FILE_MARKDOWN, "file/markdown"),
    (FILE_MARKDOWN_MDX, "file/markdown-mdx"),
    (FILE_NIX, "file/nix"),
    (FILE_PACKAGE_JSON, "file/package-json"),
    (FILE_PDF, "file/pdf"),
    (FILE_PHP, "file/php"),
    (FILE_PNPM, "file/pnpm"),
    (FILE_POWERSHELL, "file/powershell"),
    (FILE_PYTHON, "file/python"),
    (FILE_REACT, "file/react"),
    (FILE_REACT_TS, "file/react-ts"),
    (FILE_RUBY, "file/ruby"),
    (FILE_RUST, "file/rust"),
    (FILE_SASS, "file/sass"),
    (FILE_SVELTE, "file/svelte"),
    (FILE_SVG, "file/svg"),
    (FILE_SWIFT, "file/swift"),
    (FILE_TOML, "file/toml"),
    (FILE_TYPESCRIPT, "file/typescript"),
    (FILE_VIDEO, "file/video"),
    (FILE_VUE, "file/vue"),
    (FILE_XML, "file/xml"),
    (FILE_YAML, "file/yaml"),
    (FILE_YARN, "file/yarn"),
    (FILE_ZIG, "file/zig"),
    (FILE_ZIP, "file/zip"),
];

/// An icon element for an embedded asset path. Size and colour are set by the
/// caller (`.size(..)`, `.text_color(..)`), matching the web app's
/// `[&_svg]:size-4` idiom.
pub fn icon(path: &'static str) -> Svg {
    svg().path(path).flex_none()
}

/// The sidebar-toggle glyph: a rounded frame holding a panel whose width morphs 5.5 → 1.75 as the sidebar closes.
/// gpui SVGs are static, so it is drawn from quads in the source's 24-unit
/// space, scaled to `size`. `open` is the morph progress (1 = open — drive it
/// from the shell's `WidthTween` so the glyph moves with the pane width);
/// `right` mirrors the panel for the right pane's toggle.
pub fn sidebar_glyph(open: f32, right: bool, size: f32, color: Hsla) -> Div {
    let s = size / 24.0;
    // `<rect x=3 y=4 w=18 h=16 rx=4 stroke-width=1.75>`: the centered stroke
    // grows the box by half the stroke on each side.
    let stroke = 1.75;
    let frame = div()
        .absolute()
        .left(px((3.0 - stroke / 2.0) * s))
        .top(px((4.0 - stroke / 2.0) * s))
        .w(px((18.0 + stroke) * s))
        .h(px((16.0 + stroke) * s))
        .rounded(px((4.0 + stroke / 2.0) * s))
        .border(px(stroke * s))
        .border_color(color);
    // `<rect class=zi-panel x=6.5 y=7.5 w=5.5 h=9 rx=.875>`; closed: w=1.75.
    let inset = px(6.5 * s);
    let panel = div()
        .absolute()
        .top(px(7.5 * s))
        .w(px(crate::motion::lerp(1.75, 5.5, open.clamp(0.0, 1.0)) * s))
        .h(px(9.0 * s))
        .rounded(px(0.875 * s))
        .bg(color);
    let panel = if right {
        panel.right(inset)
    } else {
        panel.left(inset)
    };
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .child(frame)
        .child(panel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_asset_loads_and_parses() {
        let assets = Assets;
        for path in assets.list("").unwrap() {
            let bytes = assets
                .load(&path)
                .unwrap()
                .unwrap_or_else(|| panic!("missing asset {path}"));
            if path.ends_with(".png") {
                assert!(bytes.starts_with(b"\x89PNG"), "{path} is not a png");
                continue;
            }
            if path.ends_with(".ttf") {
                // TrueType magic: 0x00 0x01 0x00 0x00.
                assert!(bytes.starts_with(&[0, 1, 0, 0]), "{path} is not a ttf");
                continue;
            }
            let text = std::str::from_utf8(&bytes).expect("icon svg is utf-8");
            assert!(text.contains("<svg"), "{path} is not an svg");
            assert!(text.contains("viewBox"), "{path} lacks a viewBox");
        }
    }

    #[test]
    fn unknown_paths_are_none() {
        assert!(Assets.load("icons/nope.svg").unwrap().is_none());
    }

    #[test]
    fn list_filters_by_prefix() {
        assert!(!Assets.list("icons/").unwrap().is_empty());
        assert_eq!(Assets.list("providers/").unwrap().len(), 31);
        assert_eq!(Assets.list("apps/").unwrap().len(), 9);
        assert_eq!(Assets.list("fonts/").unwrap().len(), 2);
    }
}
