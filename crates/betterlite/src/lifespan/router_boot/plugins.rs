use std::path::Path;
use std::sync::Arc;

use betterlite_config::sections::routing_plugins::ComplexityPlugins;
use betterlite_config::types::Config;
use betterlite_router::routing_plugins::{ClassifierPlugin, RoutingPlugin, TierPlugins};
use betterlite_server::routing::routing_plugins::PythonPlugin;
use betterlite_server_inference::routing_plugins::{
    PluginConfig, PluginResolveError, resolve_complexity_plugins, resolve_routing_plugins,
};
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::slots::LoadedHook;

// the router-level plugins in config order, and each model_list entry's complexity plugins at its index
#[derive(Default)]
pub struct BootPlugins {
    pub router: Vec<Arc<dyn RoutingPlugin>>,
    pub tiers: Vec<Option<TierPlugins>>,
}

// load_config's order: each model_list entry's complexity plugins, then router_settings.plugins
pub async fn resolve_plugins(
    config: &Config,
    hooks: &PythonHooks,
    config_path: Option<&Path>,
) -> Result<BootPlugins, PluginResolveError> {
    let settings = &config.sections.routing_plugins;
    let mut tiers = Vec::with_capacity(settings.deployments.len());
    for (deployment, entry) in config.model_list.iter().zip(&settings.deployments) {
        let tier = match entry {
            Some(declared) => {
                Some(tier_plugins(hooks, &deployment.model_name, declared, config_path).await?)
            }
            None => None,
        };
        tiers.push(tier);
    }
    let label = "router_settings.plugins";
    let loaded = resolve_routing_plugins(Some(hooks), &settings.router_plugins, config_path, label);
    Ok(BootPlugins {
        router: routing(loaded.await?),
        tiers,
    })
}

async fn tier_plugins(
    hooks: &PythonHooks,
    model_name: &str,
    declared: &ComplexityPlugins,
    config_path: Option<&Path>,
) -> Result<TierPlugins, PluginResolveError> {
    let plugin_config = PluginConfig {
        plugins: Some(declared.plugins.clone()),
        classifier_plugin: declared.classifier_plugin.clone(),
    };
    let resolved =
        resolve_complexity_plugins(Some(hooks), model_name, &plugin_config, config_path).await?;
    let classifier = resolved
        .classifier
        .map(|hook| -> Arc<dyn ClassifierPlugin> { Arc::new(PythonPlugin { hook }) });
    Ok(TierPlugins {
        plugins: routing(resolved.plugins),
        classifier,
        classifier_timeout: declared.classifier_timeout,
    })
}

fn routing(hooks: Vec<LoadedHook>) -> Vec<Arc<dyn RoutingPlugin>> {
    hooks
        .into_iter()
        .map(|hook| -> Arc<dyn RoutingPlugin> { Arc::new(PythonPlugin { hook }) })
        .collect()
}
