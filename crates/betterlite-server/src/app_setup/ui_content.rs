use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rustix::fs::{Access, access};

use super::AppSetupError;
use super::ui_folder::is_ui_restructured;

const ASSET_PREFIX: &str = "/litellm-asset-prefix";
const UI_CONFIG_PATH: &str = "/litellm/.well-known/litellm-ui-config";
const BINARY_SUFFIXES: [&str; 9] = [
    ".png", ".jpg", ".jpeg", ".gif", ".ico", ".woff", ".woff2", ".ttf", ".eot",
];
const SKIPPED_SEGMENTS: [&str; 2] = ["_next", "litellm-asset-prefix"];
const HTML_SUFFIX: &str = ".html";
const INDEX_HTML: &str = "index.html";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderAccess {
    Writable,
    ReadOnly,
}

// os.access(ui_path, os.W_OK), injected so the read-only branches stay testable as root
#[must_use]
pub fn folder_access(path: &Path) -> FolderAccess {
    match access(path, Access::WRITE_OK) {
        Ok(()) => FolderAccess::Writable,
        Err(_) => FolderAccess::ReadOnly,
    }
}

// The restructuring block: skip a pre-restructured folder, warn on a read-only one, else move the files
pub fn restructure_ui_folder(ui_path: &Path) -> Result<(), AppSetupError> {
    if is_ui_restructured(ui_path) {
        tracing::info!(
            "Skipping UI restructuring: {} is already pre-restructured",
            ui_path.display()
        );
        return Ok(());
    }
    restructure_ui_folder_with(ui_path, folder_access(ui_path))
}

pub(super) fn restructure_ui_folder_with(
    ui_path: &Path,
    access: FolderAccess,
) -> Result<(), AppSetupError> {
    if access == FolderAccess::ReadOnly {
        tracing::warn!(
            "Cannot restructure UI at {}: path is not writable. UI may not work correctly for extensionless routes. Pre-build and restructure UI in Dockerfile for read-only deployments.",
            ui_path.display()
        );
        return Ok(());
    }
    restructure_ui_html(ui_path)?;
    tracing::info!("Restructured UI directory: {}", ui_path.display());
    Ok(())
}

// litellm.proxy.proxy_server._restructure_ui_html_files
pub fn restructure_ui_html(ui_root: &Path) -> Result<(), AppSetupError> {
    if !ui_root.is_dir() {
        return Ok(());
    }
    restructure_directory(ui_root, ui_root)
}

fn restructure_directory(ui_root: &Path, current: &Path) -> Result<(), AppSetupError> {
    if skipped_directory(ui_root, current) {
        return Ok(());
    }
    let entries = match fs::read_dir(current) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    let mut directories: Vec<PathBuf> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // os.walk lists a symlinked directory but does not descend into it
            if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                directories.push(path);
            }
        } else {
            files.push(path);
        }
    }
    for file in files {
        restructure_file(&file)?;
    }
    for directory in directories {
        restructure_directory(ui_root, &directory)?;
    }
    Ok(())
}

fn skipped_directory(ui_root: &Path, current: &Path) -> bool {
    let Ok(relative) = current.strip_prefix(ui_root) else {
        return false;
    };
    let Some(first) = relative.components().next() else {
        return false;
    };
    let name = first.as_os_str();
    SKIPPED_SEGMENTS
        .iter()
        .any(|segment| name == OsStr::new(segment))
}

pub(super) fn restructure_file(file: &Path) -> Result<(), AppSetupError> {
    let Some(name) = file.file_name().and_then(OsStr::to_str) else {
        return Ok(());
    };
    if !name.ends_with(HTML_SUFFIX) || name == INDEX_HTML {
        return Ok(());
    }
    let target_directory = file.with_extension("");
    let target = target_directory.join(INDEX_HTML);
    fs::create_dir_all(&target_directory)?;
    match fs::rename(file, &target) {
        Ok(()) => Ok(()),
        // another process may have moved the file already
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppSetupError::Io { source: error }),
    }
}

// litellm.proxy.proxy_server's server_root_path replacement over every non-binary, UTF-8 file
pub fn rewrite_root_path(ui_path: &Path, server_root_path: &str) {
    if server_root_path.is_empty() || server_root_path == "/" {
        return;
    }
    rewrite_root_path_with(ui_path, server_root_path, folder_access(ui_path));
}

pub(super) fn rewrite_root_path_with(ui_path: &Path, server_root_path: &str, access: FolderAccess) {
    if access == FolderAccess::ReadOnly {
        tracing::warn!(
            "Cannot apply server_root_path replacements to UI at {}: path is not writable. Ensure server_root_path is '/' or pre-process UI files in Dockerfile with custom server_root_path.",
            ui_path.display()
        );
        return;
    }
    rewrite_folder(ui_path, server_root_path);
}

fn rewrite_folder(root: &Path, server_root_path: &str) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                rewrite_folder(&path, server_root_path);
            }
        } else {
            rewrite_file(&path, server_root_path);
        }
    }
}

fn rewrite_file(path: &Path, server_root_path: &str) {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return;
    };
    if BINARY_SUFFIXES.iter().any(|suffix| name.ends_with(suffix)) {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let modified = content.replace(ASSET_PREFIX, server_root_path).replace(
        UI_CONFIG_PATH,
        &format!("{server_root_path}/.well-known/litellm-ui-config"),
    );
    match fs::write(path, modified) {
        Ok(()) | Err(_) => {}
    }
}
