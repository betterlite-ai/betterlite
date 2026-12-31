use betterlite_config::loader::ConfigError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use serde_json::Number;

use super::catalog::{CatalogError, adaptive_error};

// The loader checks unknown keys only once every view parses, so a deferred object keeps them beside stand-ins.
pub(super) fn defer(
    probe: &mut DeploymentSpec,
    router: bool,
) -> Result<Option<ConfigError>, CatalogError> {
    let (name, read, required, stand_in) = if router {
        (
            "adaptive_router_config",
            ["available_models", "weights"],
            "available_models",
            Json::List(Vec::new()),
        )
    } else {
        (
            "adaptive_router_preferences",
            ["quality_tier", "strengths"],
            "quality_tier",
            Json::Number(Number::from(1_u8)),
        )
    };
    let Some(original) = fields(probe, router).get(name).cloned() else {
        return Ok(None);
    };
    let Some(error) = adaptive_error(probe, router)? else {
        return Ok(None);
    };
    let Json::Object(object) = original else {
        fields(probe, router).shift_remove(name);
        return Ok(Some(error));
    };
    let mut kept = object.clone();
    kept.entry(required.to_owned())
        .or_insert_with(|| stand_in.clone());
    let mut bare = object;
    bare.retain(|key, _| !read.contains(&key.as_str()));
    bare.insert(required.to_owned(), stand_in);
    // Keys nested in a well-formed value stay too, unless that value is what failed.
    for candidate in [kept, bare] {
        fields(probe, router).insert(name.to_owned(), Json::Object(candidate));
        if adaptive_error(probe, router)?.is_none() {
            break;
        }
    }
    Ok(Some(error))
}

const fn fields(spec: &mut DeploymentSpec, router: bool) -> &mut JsonObject {
    if router {
        &mut spec.litellm_params
    } else {
        &mut spec.model_info
    }
}
