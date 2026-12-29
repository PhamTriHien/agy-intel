use std::path::{Path, PathBuf};

use crate::lsp::registry::LspFamily;
use crate::util::paths::{is_drive_or_fs_root, normalize_existing_path};

pub fn find_project_root(
    file_path: &Path,
    family: LspFamily,
    fallback_cwd: Option<&Path>,
) -> PathBuf {
    let start_dir = if file_path.is_dir() {
        normalize_existing_path(file_path)
    } else {
        file_path
            .parent()
            .map(normalize_existing_path)
            .unwrap_or_else(|| normalize_existing_path(file_path))
    };

    if family == LspFamily::Rust {
        if let Some(cargo_root) = find_rust_workspace_or_crate_root(&start_dir) {
            return cargo_root;
        }
    } else if let Some(marker_root) = walk_up_for_markers(&start_dir, family_markers(family)) {
        return marker_root;
    }

    if let Some(git_root) = walk_up_for_markers(&start_dir, &[".git"]) {
        return git_root;
    }

    if let Some(cwd) = fallback_cwd {
        let clean_cwd = normalize_existing_path(cwd);
        if !is_drive_or_fs_root(&clean_cwd) && start_dir.starts_with(&clean_cwd) {
            return clean_cwd;
        }
    }

    start_dir
}

fn find_rust_workspace_or_crate_root(start_dir: &Path) -> Option<PathBuf> {
    let mut nearest_crate: Option<PathBuf> = None;
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            if nearest_crate.is_none() {
                nearest_crate = Some(dir.to_path_buf());
            }
            if let Ok(text) = std::fs::read_to_string(&manifest) {
                if text.contains("[workspace]") {
                    return Some(dir.to_path_buf());
                }
            }
        }
        cur = dir.parent();
    }
    nearest_crate
}

fn walk_up_for_markers(start_dir: &Path, markers: &[&str]) -> Option<PathBuf> {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        if is_drive_or_fs_root(dir) {
            break;
        }
        for marker in markers {
            if dir.join(marker).exists() {
                return Some(dir.to_path_buf());
            }
        }
        cur = dir.parent();
    }
    None
}

fn family_markers(family: LspFamily) -> &'static [&'static str] {
    match family {
        LspFamily::Rust => &["Cargo.toml"],
        LspFamily::Dart => &["pubspec.yaml"],
        LspFamily::TypeScript => &["tsconfig.json", "jsconfig.json", "package.json"],
        LspFamily::Python => &["pyproject.toml", "pyrightconfig.json", "setup.py"],
        LspFamily::Cpp => &["compile_commands.json", ".clangd", "CMakeLists.txt"],
        LspFamily::Go => &["go.work", "go.mod"],
        LspFamily::Java => &[
            "settings.gradle",
            "settings.gradle.kts",
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
        ],
    }
}
