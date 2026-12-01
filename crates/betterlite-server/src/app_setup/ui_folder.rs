use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::AppSetupError;

pub const NON_ROOT_ENV: &str = "LITELLM_NON_ROOT";
pub const UI_PATH_ENV: &str = "LITELLM_UI_PATH";
pub const DEFAULT_RUNTIME_UI_PATH: &str = "/var/lib/litellm/ui";
const UI_READY_MARKER: &str = ".litellm_ui_ready";
const INDEX_HTML: &str = "index.html";
const NEXT_DIR: &str = "_next";

// litellm.proxy.proxy_server._validate_ui_directory
#[must_use]
pub fn validate_ui_folder(ui_path: &Path) -> bool {
    if !ui_path.is_dir() {
        return false;
    }
    let has_entry_point = ui_path.join(INDEX_HTML).exists();
    has_entry_point && ui_path.join(NEXT_DIR).is_dir()
}

// litellm.proxy.proxy_server._is_ui_pre_restructured
#[must_use]
pub fn is_ui_restructured(ui_dir: &Path) -> bool {
    if !ui_dir.is_dir() {
        return false;
    }
    let marker = ui_dir.join(UI_READY_MARKER);
    if marker.exists() {
        tracing::debug!("Found UI ready marker: {}", marker.display());
        return true;
    }
    if !ui_dir.join(INDEX_HTML).exists() {
        return false;
    }
    let entries = match fs::read_dir(ui_dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(
                "Could not scan {} for restructuring detection: {error}",
                ui_dir.display()
            );
            return false;
        }
    };
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('_') {
            continue;
        }
        if entry.path().join(INDEX_HTML).exists() {
            tracing::debug!("Detected restructured UI via pattern: found {name}/{INDEX_HTML}");
            return true;
        }
    }
    false
}

// litellm.proxy.proxy_server._select_ui_directory, with the runtime folder chosen from the environment
#[must_use]
pub fn select_ui_folder(env: &BTreeMap<String, String>, packaged: &Path) -> PathBuf {
    let runtime = runtime_ui_path(env, packaged);
    if let Some(message) = packaged_invalid_message(packaged, validate_ui_folder(packaged)) {
        tracing::error!("{message}");
    }
    let chosen = choose_ui_path(packaged, &runtime);
    if let Some(message) = selected_invalid_message(&chosen, validate_ui_folder(&chosen)) {
        tracing::error!("{message}");
    }
    chosen
}

pub(super) fn packaged_invalid_message(ui_path: &Path, valid: bool) -> Option<String> {
    if valid {
        return None;
    }
    Some(format!(
        "Packaged UI at {} is invalid or incomplete. UI may not function correctly.",
        ui_path.display()
    ))
}

pub(super) fn selected_invalid_message(ui_path: &Path, valid: bool) -> Option<String> {
    if valid {
        return None;
    }
    Some(format!(
        "Selected UI path {} is invalid or incomplete. UI may not work correctly.",
        ui_path.display()
    ))
}

// LITELLM_NON_ROOT moves the default out of site-packages; LITELLM_UI_PATH overrides the default
pub(super) fn runtime_ui_path(env: &BTreeMap<String, String>, packaged: &Path) -> PathBuf {
    let non_root = env
        .get(NON_ROOT_ENV)
        .is_some_and(|value| value.to_lowercase() == "true");
    let default_runtime_path = if non_root {
        PathBuf::from(DEFAULT_RUNTIME_UI_PATH)
    } else {
        packaged.to_path_buf()
    };
    env.get(UI_PATH_ENV)
        .map_or(default_runtime_path, |value| PathBuf::from(value.as_str()))
}

// The runtime folder is used as is when it holds content, filled from the packaged folder when
// empty, and the packaged folder answers when the copy fails
// both sides of the equality return the same folder, so only the log line changes when it flips
#[cfg_attr(test, mutants::skip)]
fn choose_ui_path(packaged: &Path, runtime: &Path) -> PathBuf {
    if runtime.as_os_str() == packaged.as_os_str() {
        tracing::info!("Using packaged UI directory: {}", packaged.display());
        return packaged.to_path_buf();
    }
    let restructured = is_ui_restructured(runtime);
    if dir_has_content(runtime) {
        if restructured {
            tracing::info!("Using pre-restructured UI at {}", runtime.display());
        } else {
            tracing::warn!(
                "UI at {} has content but is not properly restructured. Will attempt to restructure in place.",
                runtime.display()
            );
        }
        return runtime.to_path_buf();
    }
    tracing::info!(
        "UI not found at {}. Attempting to populate from packaged UI.",
        runtime.display()
    );
    match try_populate_ui_folder(packaged, runtime) {
        Ok(()) => runtime.to_path_buf(),
        Err(error) => {
            tracing::warn!(
                "Failed to populate UI at {}: {error}. Falling back to packaged UI at {}. For read-only deployments, pre-build UI in Dockerfile or set LITELLM_UI_PATH to a writable emptyDir volume.",
                runtime.display(),
                packaged.display()
            );
            packaged.to_path_buf()
        }
    }
}

// litellm.proxy.proxy_server._dir_has_content, with a scan error treated as an empty folder
fn dir_has_content(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_some(),
        Err(error) => {
            tracing::debug!("Could not scan {} for content: {error}", path.display());
            false
        }
    }
}

// litellm.proxy.proxy_server._try_populate_ui_directory
pub(super) fn try_populate_ui_folder(source: &Path, target: &Path) -> Result<(), AppSetupError> {
    fs::create_dir_all(target)?;
    if !dir_has_content(target) && dir_has_content(source) {
        copy_folder(source, target)?;
        tracing::info!("Successfully populated UI at {}", target.display());
        return Ok(());
    }
    Err(AppSetupError::InvalidPopulateState)
}

// shutil.copytree(source, target, dirs_exist_ok=True), which follows symlinks
fn copy_folder(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            copy_folder(&path, &destination)?;
        } else {
            fs::copy(&path, &destination)?;
        }
    }
    Ok(())
}
