use betterlite_config::loader::ConfigError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::kinds::joins_adaptive_routing;
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};
use serde_json::Number;

use super::catalog::{CatalogError, adaptive_error};

// The loader checks unknown keys only once every view parses, so a deferred object keeps them beside stand-ins.
pub(super) fn defer(
    probe: &mut DeploymentSpec,
    index: usize,
    router: bool,
) -> Result<Option<ConfigError>, CatalogError> {
    let (name, required, stand_in) = if router {
        (
            "adaptive_router_config",
            "available_models",
            Json::List(Vec::new()),
        )
    } else {
        (
            "adaptive_router_preferences",
            "quality_tier",
            Json::Number(Number::from(1_u8)),
        )
    };
    let Some(value) = fields(probe, router).get(name) else {
        return Ok(None);
    };
    let object = matches!(value, Json::Object(_));
    let Some(error) = adaptive_error(probe, index, router)? else {
        return Ok(None);
    };
    let owner = fields(probe, router);
    if !object {
        owner.shift_remove(name);
        return Ok(Some(error));
    }
    if let Some(Json::Object(settings)) = owner.get_mut(name) {
        settings.insert(required.to_owned(), stand_in);
    }
    if adaptive_error(probe, index, router)?.is_some()
        && let Some(Json::Object(settings)) = fields(probe, router).get_mut(name)
    {
        strip_optional(settings, router);
    }
    Ok(Some(error))
}

// Only recognized members go, so every unknown key, nested ones included, still reaches the loader.
fn strip_optional(settings: &mut JsonObject, router: bool) {
    if !router {
        settings.shift_remove("strengths");
        return;
    }
    if let Some(Json::Object(weights)) = settings.get_mut("weights") {
        weights.shift_remove("quality");
        weights.shift_remove("cost");
        return;
    }
    settings.shift_remove("weights");
}

const fn fields(spec: &mut DeploymentSpec, router: bool) -> &mut JsonObject {
    if router {
        &mut spec.litellm_params
    } else {
        &mut spec.model_info
    }
}

// The loader numbers rows by their place in the probe, so unknown key paths get each row's catalog index back.
pub(super) fn relabel(error: CatalogError, origin: &[usize]) -> CatalogError {
    let CatalogError::Config(ConfigError::Unsupported { paths }) = error else {
        return error;
    };
    let relabeled = paths
        .into_iter()
        .map(|path| {
            let Some((position, rest)) = path
                .strip_prefix("model_list.")
                .and_then(|tail| tail.split_once('.'))
            else {
                return path;
            };
            match position
                .parse::<usize>()
                .ok()
                .and_then(|index| origin.get(index))
            {
                Some(label) => format!("model_list.{label}.{rest}"),
                None => path,
            }
        })
        .collect();
    CatalogError::Config(ConfigError::Unsupported { paths: relabeled })
}

// upsert_deployment runs the adaptive pass only when the new or the replaced deployment takes part in it
pub(super) fn participates(
    published: &DeploymentCatalog,
    spec: &DeploymentSpec,
    replaced: Option<&usize>,
) -> bool {
    let previous = replaced.and_then(|index| published.models.get(*index));
    [Some(spec), previous].into_iter().flatten().any(|row| {
        joins_adaptive_routing(
            &row.litellm_params,
            |model| match classify_strategy_router_model(model) {
                Some(StrategyRouterKind::Adaptive) => Some("adaptive"),
                Some(StrategyRouterKind::Complexity) => Some("complexity"),
                Some(StrategyRouterKind::Semantic | StrategyRouterKind::Quality) | None => None,
            },
        )
    })
}
