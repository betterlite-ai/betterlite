use std::path::Path;

use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::slots::{HookSlot, LoadedHook};

use super::PluginResolveError;

pub(super) async fn load_plugin(
    hooks: Option<&PythonHooks>,
    path: &str,
    config_path: Option<&Path>,
    label: &str,
    slot: HookSlot,
) -> Result<LoadedHook, PluginResolveError> {
    let host = hooks.ok_or_else(|| PluginResolveError::PythonHostMissing {
        label: label.to_owned(),
    })?;
    host.load_hook(slot, path)
        .await
        .map_err(|source| PluginResolveError::Load {
            label: label.to_owned(),
            config_path: config_path.map(Path::to_path_buf),
            source: Box::new(source),
        })
}
