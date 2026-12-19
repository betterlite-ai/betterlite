use std::collections::BTreeMap;
use std::env::current_exe;
use std::path::Path;

use axum::Router;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::dashboard_assets::{Raw, Settings};
use betterlite_server_ops::app_setup::ui_content::{restructure_ui_folder, rewrite_root_path};
use betterlite_server_ops::app_setup::ui_folder::{
    UI_PATH_ENV, select_ui_folder, validate_ui_folder,
};

use self::assets::Paths;

pub mod assets;
mod files;
pub mod ranges;
mod tests;

pub(super) fn mount(router: Router, env: &BTreeMap<String, String>, root: &str) -> Router {
    let executable = match current_exe() {
        Ok(path) => path,
        Err(error) => {
            tracing::error!(%error, "cannot locate the packaged admin UI");
            return router;
        }
    };
    // The edge injects its environment snapshot before the static routes are added.
    match Raw::default().convert(env) {
        Ok(settings) => mount_at(router, &settings, root, &executable),
        Err(error) => {
            tracing::error!(%error, "invalid dashboard asset settings");
            router
        }
    }
}

fn mount_at(router: Router, settings: &Settings, root: &str, executable: &Path) -> Router {
    let paths = Paths::resolve(settings, executable);
    let mut inputs = BTreeMap::new();
    // create_dir_all("") succeeds in Rust, but copying there would overwrite the working directory.
    if paths.runtime_ui.as_os_str().is_empty() {
        tracing::warn!("empty UI path cannot be populated, using the packaged UI");
    } else if let Some(runtime) = paths.runtime_ui.to_str() {
        inputs.insert(UI_PATH_ENV.to_owned(), runtime.to_owned());
    }
    let folder = select_ui_folder(&inputs, &paths.packaged_ui);
    if !validate_ui_folder(&folder) {
        tracing::warn!(folder = %folder.display(), "admin UI bundle is missing or incomplete");
        return router;
    }
    // A privileged gateway can pass access(W_OK) even on an explicitly read-only bundle.
    if folder
        .metadata()
        .is_ok_and(|info| info.permissions().readonly())
    {
        tracing::warn!(folder = %folder.display(), "admin UI is not writable, leaving files unchanged");
    } else {
        rewrite_root_path(&folder, root);
        if let Err(error) = restructure_ui_folder(&folder) {
            tracing::error!(%error, folder = %folder.display(), "cannot prepare the admin UI");
            return router;
        }
    }
    assets::routes(router, &folder, root)
}
