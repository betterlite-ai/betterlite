use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::ConfigValue;

use super::RouterBootError;

const ROUTER_SETTINGS: &str = "router_settings";
const LITELLM_PARAMS: &str = "litellm_params";
const COMPLEXITY_CONFIG: &str = "complexity_router_config";

pub(super) const ROUTER_PLUGINS_KEY: &str = "router_settings.plugins";
pub(super) const COMPLEXITY_PLUGINS_KEY: &str = "complexity_router_config.plugins";
pub(super) const CLASSIFIER_PLUGIN_KEY: &str = "complexity_router_config.classifier_plugin";

pub(super) fn refuse_router_settings(config: &Config) -> Result<(), RouterBootError> {
    let Some(ConfigValue::Object(settings)) = config.document.values.get(ROUTER_SETTINGS) else {
        return Ok(());
    };
    match settings.get("plugins") {
        Some(ConfigValue::List(entries)) if !entries.is_empty() => {
            Err(RouterBootError::RoutingPluginUnsupported {
                key: ROUTER_PLUGINS_KEY,
            })
        }
        Some(
            ConfigValue::Null
            | ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_)
            | ConfigValue::Object(_),
        )
        | None => Ok(()),
    }
}

pub(super) fn refuse_model(model: &JsonObject) -> Result<(), RouterBootError> {
    let Some(Json::Object(params)) = model.get(LITELLM_PARAMS) else {
        return Ok(());
    };
    let Some(Json::Object(config)) = params.get(COMPLEXITY_CONFIG) else {
        return Ok(());
    };
    if let Some(Json::List(plugins)) = config.get("plugins")
        && !plugins.is_empty()
    {
        return Err(RouterBootError::RoutingPluginUnsupported {
            key: COMPLEXITY_PLUGINS_KEY,
        });
    }
    match config.get("classifier_plugin") {
        Some(Json::Text(_)) => Err(RouterBootError::RoutingPluginUnsupported {
            key: CLASSIFIER_PLUGIN_KEY,
        }),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => Ok(()),
    }
}
