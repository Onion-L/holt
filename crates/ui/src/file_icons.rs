//! File-type icons: what a path names (by file name, then extension) → an
//! embedded full-colour icon. A path nothing knows is the set's generic file,
//! never a missing glyph.
//!
//! The icons under `assets/icons/file/` are the **Material Icon Theme**
//! (MIT — the license text sits beside the assets): glyphs with their own
//! colours, so they render through `img` at their 16px intrinsic size — the
//! tinted `svg` path would flatten every colour into one mask.

use crate::icons;

/// A file kind's icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIcon {
    /// The embedded asset path, for `img`.
    pub asset: &'static str,
}

const fn kind(asset: &'static str) -> FileIcon {
    FileIcon { asset }
}

/// What a path with no kind of its own wears.
pub const GENERIC: FileIcon = kind(icons::FILE_DEFAULT);

/// The icon for whatever `path` names. The file name's own rules come first
/// (`Cargo.toml`, `.gitignore`, `Dockerfile`, `README.md`), then the
/// extension; matching is case-insensitive and only the file name after the
/// last `/` is read.
pub fn file_icon(path: &str) -> FileIcon {
    let name = match path.rsplit('/').next() {
        Some(name) => name.to_ascii_lowercase(),
        None => return GENERIC,
    };
    by_name(&name)
        .or_else(|| by_extension(extension_of(&name)))
        .unwrap_or(GENERIC)
}

/// The extension after the last dot — empty for a dotfile's whole name (`.env`
/// is a name, not an `.env` extension).
fn extension_of(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some(("", _)) | None => "",
        Some((_, ext)) => ext,
    }
}

/// File names that mean something an extension cannot say, and README files,
/// which are Markdown whatever they are called (`README`, `README.zh-CN.md`).
/// The set has no lock-file icon for a package manager's lockfile, so each
/// wears its package manager's.
fn by_name(name: &str) -> Option<FileIcon> {
    Some(match name {
        "cargo.toml" | "cargo.lock" => kind(icons::FILE_RUST),
        "package.json" | "package-lock.json" | "npm-shrinkwrap.json" => {
            kind(icons::FILE_PACKAGE_JSON)
        }
        "yarn.lock" => kind(icons::FILE_YARN),
        "pnpm-lock.yaml" => kind(icons::FILE_PNPM),
        "bun.lock" | "bun.lockb" => kind(icons::FILE_BUN),
        "go.mod" | "go.sum" => kind(icons::FILE_GO),
        "pyproject.toml" => kind(icons::FILE_PYTHON),
        "dockerfile" => kind(icons::FILE_DOCKER),
        "docker-compose.yml" | "docker-compose.yaml" | "compose.yml" | "compose.yaml" => {
            kind(icons::FILE_DOCKER)
        }
        "makefile" | "gnumakefile" => kind(icons::FILE_MAKEFILE),
        "cmakelists.txt" => kind(icons::FILE_CMAKE),
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitkeep" | ".gitconfig" => {
            kind(icons::FILE_GIT)
        }
        ".editorconfig" => kind(icons::FILE_EDITORCONFIG),
        "license" | "licence" | "copying" => kind(icons::FILE_LICENSE),
        "readme" => kind(icons::FILE_MARKDOWN),
        _ => return by_name_prefix(name),
    })
}

/// Kinds that cover a family of names: `LICENSE-MIT.txt`, `README.md`,
/// `Dockerfile.dev`.
fn by_name_prefix(name: &str) -> Option<FileIcon> {
    if name.starts_with("license-")
        || name.starts_with("license.")
        || name.starts_with("licence-")
        || name.starts_with("licence.")
    {
        return Some(kind(icons::FILE_LICENSE));
    }
    if name.starts_with("readme.") || name.starts_with("readme-") || name.starts_with("readme_") {
        // Still Markdown by extension; this only catches a README nothing else knows.
        return by_extension(extension_of(name)).or(Some(kind(icons::FILE_MARKDOWN)));
    }
    if name.starts_with("dockerfile.") {
        return Some(kind(icons::FILE_DOCKER));
    }
    None
}

fn by_extension(ext: &str) -> Option<FileIcon> {
    Some(match ext {
        "rs" => kind(icons::FILE_RUST),
        "toml" => kind(icons::FILE_TOML),
        "lock" => kind(icons::FILE_LOCK),
        "json" | "jsonc" | "json5" | "webmanifest" => kind(icons::FILE_JSON),
        "yml" | "yaml" => kind(icons::FILE_YAML),
        "xml" | "plist" => kind(icons::FILE_XML),
        "md" | "markdown" => kind(icons::FILE_MARKDOWN),
        "mdx" => kind(icons::FILE_MARKDOWN_MDX),
        "ts" | "mts" | "cts" => kind(icons::FILE_TYPESCRIPT),
        "tsx" => kind(icons::FILE_REACT_TS),
        "jsx" => kind(icons::FILE_REACT),
        "js" | "mjs" | "cjs" => kind(icons::FILE_JAVASCRIPT),
        "html" | "htm" => kind(icons::FILE_HTML),
        "css" => kind(icons::FILE_CSS),
        "scss" | "sass" => kind(icons::FILE_SASS),
        "less" => kind(icons::FILE_LESS),
        "vue" => kind(icons::FILE_VUE),
        "svelte" => kind(icons::FILE_SVELTE),
        "py" | "pyi" => kind(icons::FILE_PYTHON),
        "go" => kind(icons::FILE_GO),
        "c" | "h" => kind(icons::FILE_C),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => kind(icons::FILE_CPP),
        "java" => kind(icons::FILE_JAVA),
        "kt" | "kts" => kind(icons::FILE_KOTLIN),
        "swift" => kind(icons::FILE_SWIFT),
        "rb" => kind(icons::FILE_RUBY),
        "php" => kind(icons::FILE_PHP),
        "lua" => kind(icons::FILE_LUA),
        "zig" => kind(icons::FILE_ZIG),
        "dart" => kind(icons::FILE_DART),
        "ex" | "exs" => kind(icons::FILE_ELIXIR),
        "hs" => kind(icons::FILE_HASKELL),
        "nix" => kind(icons::FILE_NIX),
        "cmake" => kind(icons::FILE_CMAKE),
        "sql" => kind(icons::FILE_DATABASE),
        "graphql" | "gql" => kind(icons::FILE_GRAPHQL),
        "ps1" | "psm1" | "psd1" => kind(icons::FILE_POWERSHELL),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif" | "ico" | "tiff" => {
            kind(icons::FILE_IMAGE)
        }
        "svg" => kind(icons::FILE_SVG),
        "mp4" | "mov" | "webm" | "mkv" | "avi" => kind(icons::FILE_VIDEO),
        "mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac" => kind(icons::FILE_AUDIO),
        "woff" | "woff2" | "ttf" | "otf" => kind(icons::FILE_FONT),
        "pdf" => kind(icons::FILE_PDF),
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" => kind(icons::FILE_ZIP),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AssetSource as _;

    #[test]
    fn file_names_win_over_extensions() {
        assert_eq!(file_icon("Cargo.toml").asset, icons::FILE_RUST);
        assert_eq!(file_icon("Cargo.lock").asset, icons::FILE_RUST);
        assert_eq!(
            file_icon("site/package.json").asset,
            icons::FILE_PACKAGE_JSON
        );
        assert_eq!(
            file_icon("package-lock.json").asset,
            icons::FILE_PACKAGE_JSON
        );
        assert_eq!(file_icon("yarn.lock").asset, icons::FILE_YARN);
        assert_eq!(file_icon("poetry.lock").asset, icons::FILE_LOCK);
        assert_eq!(file_icon("Dockerfile").asset, icons::FILE_DOCKER);
        assert_eq!(file_icon(".gitignore").asset, icons::FILE_GIT);
        assert_eq!(file_icon("pyproject.toml").asset, icons::FILE_PYTHON);
        assert_eq!(file_icon("LICENSE-MIT.txt").asset, icons::FILE_LICENSE);
    }

    #[test]
    fn readme_files_wear_the_markdown_icon() {
        assert_eq!(file_icon("frontend/README.md").asset, icons::FILE_MARKDOWN);
        assert_eq!(file_icon("README.zh-CN.md").asset, icons::FILE_MARKDOWN);
        assert_eq!(file_icon("README").asset, icons::FILE_MARKDOWN);
    }

    #[test]
    fn extensions_pick_their_kind_case_insensitively() {
        assert_eq!(file_icon("crates/ui/src/lib.rs").asset, icons::FILE_RUST);
        assert_eq!(file_icon("site/x.YAML").asset, icons::FILE_YAML);
        assert_eq!(file_icon("dir/app.tsx").asset, icons::FILE_REACT_TS);
        assert_eq!(file_icon("dir/app.jsx").asset, icons::FILE_REACT);
        assert_eq!(file_icon("archive.tar.gz").asset, icons::FILE_ZIP);
        assert_eq!(file_icon("logo.svg").asset, icons::FILE_SVG);
    }

    #[test]
    fn kinds_the_set_lacks_wear_the_generic_file() {
        assert_eq!(file_icon("Cargo.phony"), GENERIC);
        assert_eq!(file_icon("noext"), GENERIC);
        assert_eq!(file_icon("dir/"), GENERIC);
        assert_eq!(file_icon(""), GENERIC);
        assert_eq!(file_icon(".prettierrc"), GENERIC);
        // Shell scripts, .env files, CSV and batch files have no icon in the set.
        assert_eq!(file_icon("deploy.sh"), GENERIC);
        assert_eq!(file_icon(".env.production"), GENERIC);
        assert_eq!(file_icon("data.csv"), GENERIC);
    }

    #[test]
    fn every_kind_is_an_embedded_asset() {
        let paths = [
            "a.rs",
            "a.toml",
            "a.lock",
            "a.json",
            "a.yml",
            "a.xml",
            "a.md",
            "a.mdx",
            "a.ts",
            "a.tsx",
            "a.jsx",
            "a.js",
            "a.html",
            "a.css",
            "a.scss",
            "a.less",
            "a.vue",
            "a.svelte",
            "a.py",
            "a.go",
            "a.c",
            "a.cpp",
            "a.java",
            "a.kt",
            "a.swift",
            "a.rb",
            "a.php",
            "a.lua",
            "a.zig",
            "a.dart",
            "a.ex",
            "a.hs",
            "a.nix",
            "a.cmake",
            "a.sql",
            "a.graphql",
            "a.ps1",
            "a.png",
            "a.svg",
            "a.mp4",
            "a.mp3",
            "a.woff",
            "a.pdf",
            "a.zip",
            "package.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "bun.lock",
            "Dockerfile",
            "Makefile",
            ".gitignore",
            ".editorconfig",
            "LICENSE",
            "nothing.xyz",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for path in paths {
            let icon = file_icon(path);
            let bytes = icons::Assets
                .load(icon.asset)
                .expect("asset source answers")
                .unwrap_or_else(|| panic!("{} has no embedded asset", icon.asset));
            assert!(
                bytes.starts_with(b"<svg"),
                "{} is not an svg asset",
                icon.asset
            );
            assert_eq!(
                std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|s| s.contains("width=\"16\" height=\"16\"").then_some(())),
                Some(()),
                "{} is not drawn at its 16px intrinsic size",
                icon.asset
            );
            seen.insert(icon.asset);
        }
        // Every file-type icon the asset source embeds is reachable from some path.
        let embedded = icons::Assets
            .list("icons/file/")
            .expect("asset source lists")
            .len();
        assert_eq!(
            seen.len(),
            embedded,
            "some embedded file icon no path reaches"
        );
    }
}
