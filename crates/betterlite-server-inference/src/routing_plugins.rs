use std::path::{Path, PathBuf};

use betterlite_pyhost::call_error::CallError;
use betterlite_server_management::python_hooks::slots::{HookSlot, LoadedHook};
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use thiserror::Error;

use self::interface::{PluginKind, require_interface};
use self::load::load_plugin;

mod interface;
mod load;
mod tests;

#[derive(Debug, Error)]
pub enum PluginResolveError {
    #[error("{label} requires the Python host")]
    PythonHostMissing { label: String },
    #[error("could not resolve {label} from {config_path:?}: {source}")]
    Load {
        label: String,
        config_path: Option<PathBuf>,
        #[source]
        source: Box<HooksError>,
    },
    #[error(
        "{label} entry '{path}' resolved to {repr}, which does not implement the RoutingPlugin interface (an async `run(context)` method). Fix the referenced module before starting the proxy."
    )]
    NotRoutingPlugin {
        label: String,
        path: String,
        repr: String,
    },
    #[error(
        "{label} entry '{path}' resolved to {repr}, which does not implement the ClassifierPlugin interface (an async `classify(context)` method). Fix the referenced module before starting the proxy."
    )]
    NotClassifierPlugin {
        label: String,
        path: String,
        repr: String,
    },
    #[error("could not inspect Python plugin {path:?}: {source}")]
    Inspect {
        path: String,
        #[source]
        source: Box<CallError>,
    },
}

// The config loader supplies only the plugin fields; other complexity settings stay with their owner.
#[derive(Debug, Default)]
pub struct PluginConfig {
    pub plugins: Option<Vec<String>>,
    pub classifier_plugin: Option<String>,
}

pub struct ResolvedPlugins {
    pub plugins: Vec<LoadedHook>,
    pub classifier: Option<LoadedHook>,
}

pub async fn resolve_routing_plugins(
    hooks: Option<&PythonHooks>,
    paths: &[String],
    config_path: Option<&Path>,
    label: &str,
) -> Result<Vec<LoadedHook>, PluginResolveError> {
    let mut resolved = Vec::with_capacity(paths.len());
    for path in paths {
        resolved.push(load_plugin(hooks, path, config_path, label, HookSlot::RoutingPlugin).await?);
    }
    // LiteLLM loads the entire list before checking interfaces, so import failures take precedence.
    for hook in &resolved {
        require_interface(hook, label, PluginKind::Routing).await?;
    }
    Ok(resolved)
}

pub async fn resolve_classifier_plugin(
    hooks: Option<&PythonHooks>,
    path: &str,
    config_path: Option<&Path>,
    label: &str,
) -> Result<LoadedHook, PluginResolveError> {
    let loaded = load_plugin(hooks, path, config_path, label, HookSlot::ClassifierPlugin).await?;
    require_interface(&loaded, label, PluginKind::Classifier).await?;
    Ok(loaded)
}

pub async fn resolve_complexity_plugins(
    hooks: Option<&PythonHooks>,
    model_name: &str,
    config: &PluginConfig,
    config_path: Option<&Path>,
) -> Result<ResolvedPlugins, PluginResolveError> {
    let plugins = match &config.plugins {
        Some(paths) => {
            resolve_routing_plugins(
                hooks,
                paths,
                config_path,
                &format!("complexity_router_config.plugins on model '{model_name}'"),
            )
            .await?
        }
        None => Vec::new(),
    };
    let classifier = match &config.classifier_plugin {
        Some(path) => Some(
            resolve_classifier_plugin(
                hooks,
                path,
                config_path,
                &format!("complexity_router_config.classifier_plugin on model '{model_name}'"),
            )
            .await?,
        ),
        None => None,
    };
    Ok(ResolvedPlugins {
        plugins,
        classifier,
    })
}
