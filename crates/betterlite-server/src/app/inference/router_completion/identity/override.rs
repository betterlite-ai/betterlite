use betterlite_context::non_default_params::names::EXTRA_BODY_PROVIDERS;
use betterlite_env::flag as env_flag;
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::MODEL_SET_RENAMES;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_provider::provider::Provider;
use betterlite_router::deployment_affinity::json::request_model_info;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::model_group_info::fields::text_list;
use betterlite_sdk::call_wrapper::error::{CallError, field_error};
use secrecy::SecretString;

use super::{STARTUP_INDEX, position};
use crate::app::inference::router_completion::chat_target::ChatTarget;

pub(in crate::app::inference::router_completion) fn startup_index(
    startup: &[ChatDeployment],
    request: &JsonObject,
    wanted: Option<&str>,
) -> Option<usize> {
    let id = wanted?;
    if !request.contains_key(STARTUP_INDEX) {
        return startup.iter().position(|row| row.model_id == id);
    }
    let index = position(request)?;
    let selected = startup.get(index)?.model_id.as_str();
    // A credential override can confirm the router's selection but cannot select another row.
    let original = request_model_info(request).and_then(|info| text(info, "original_model_id"));
    (selected == id || original == Some(selected)).then_some(index)
}

pub(in crate::app::inference::router_completion) fn for_attempt(
    found: &ChatDeployment,
    request: &JsonObject,
) -> Result<ChatDeployment, CallError> {
    let mut picked = found.clone();
    if let Some(Json::Text(key)) = request.get("api_key") {
        picked.api_key = Some(SecretString::from(key.clone()));
    }
    if picked.litellm_model.contains('*')
        && let Some(Json::Text(model)) = request.get("model")
    {
        picked.litellm_model.clone_from(model);
        match &mut picked.provider {
            DeploymentProvider::OpenAi { model: name } => model
                .strip_prefix("openai/")
                .unwrap_or(model)
                .clone_into(name),
            DeploymentProvider::Unsupported { model: name } => {
                let prefix = name.strip_suffix(&found.litellm_model).unwrap_or_default();
                let bare = model.strip_prefix(prefix).unwrap_or(model);
                *name = format!("{prefix}{bare}");
            }
        }
        if text(request, "custom_llm_provider").is_some() {
            apply_parameters(&mut picked, found, request)?;
        }
    }
    Ok(picked)
}

fn wildcard(row: &ChatDeployment, request: &JsonObject) -> bool {
    let team = request_model_info(request).and_then(|info| text(info, "team_public_model_name"));
    let names = [row.model_group.as_str(), row.litellm_model.as_str()];
    names.iter().chain(&team).any(|name| name.contains('*'))
}

// When the captures outnumber the stars, expansion can replace even the provider prefix.
fn reusable(row: &ChatDeployment, slug: &str, qualified: bool) -> bool {
    if Provider::slug(row) != slug {
        return false;
    }
    match &row.provider {
        DeploymentProvider::OpenAi { .. } => true,
        DeploymentProvider::Unsupported { model } => qualified || model != &row.litellm_model,
    }
}

fn arguments(request: &JsonObject, slug: Option<&str>, row: Option<&ChatDeployment>) -> JsonObject {
    let mut args = row.map_or_else(|| request.clone(), |_| JsonObject::new());
    if let Some(provider) = slug {
        let value = Json::Text(provider.to_owned());
        args.insert("custom_llm_provider".to_owned(), value);
    }
    let given = match request.get("use_xai_oauth") {
        Some(Json::Bool(set)) => Some(*set),
        Some(Json::Text(value)) => env_flag("use_xai_oauth", value).ok().flatten(),
        Some(Json::Null | Json::Number(_) | Json::List(_) | Json::Object(_)) | None => None,
    };
    if let Some(set) = given {
        args.insert("use_xai_oauth".to_owned(), Json::Bool(set));
    }
    args
}

// Only azure_ai and ai21 can change on a fixed row after a model set reload.
fn override_request<'call>(
    request: &'call JsonObject,
    startup: Option<&'call ChatDeployment>,
    declared: Option<&'call str>,
    deployment: Option<&'call str>,
) -> Option<ResolutionRequest<'call>> {
    let model = deployment.or_else(|| text(request, "model"))?;
    let custom_llm_provider =
        if deployment.is_some() || matches!(request.get("azure"), Some(Json::Bool(true))) {
            Some("azure")
        } else {
            let explicit = text(request, "custom_llm_provider");
            let expanded = model.split_once('/').map(|(slug, _)| slug);
            let sources = [declared, expanded, explicit];
            let names = MODEL_SET_RENAMES.map(|(from, _)| <&str>::from(from));
            let renaming = sources.into_iter().flatten().find(|id| names.contains(id));
            let fixed = startup.is_some_and(|row| !wildcard(row, request));
            let fallback = if fixed { Some(renaming?) } else { None };
            explicit.or(renaming)?;
            // Excess captures can replace the whole backend, so only a fixed row supplies a fallback.
            explicit.or(fallback)
        };
    Some(ResolutionRequest {
        model,
        custom_llm_provider,
        api_base: text(request, "api_base"),
        api_key: None,
    })
}

// The expanded model can change the adapter even when the caller names the startup provider.
pub(in crate::app::inference::router_completion) fn resolution_override(
    target: &ChatTarget,
    request: &JsonObject,
    startup: Option<&ChatDeployment>,
    configured: Option<&str>,
) -> Option<(String, JsonObject)> {
    let deployment = text(request, "deployment_id");
    let declared =
        configured.or_else(|| startup?.litellm_model.split_once('/').map(|(slug, _)| slug));
    let asked = override_request(request, startup, declared, deployment)?;
    let model = asked.model;
    let provider = asked.custom_llm_provider;
    let outcome = target.rows.with_context(|context| resolve(&asked, context));
    let found = outcome.as_ref().ok();
    let rebuild = || Some((model.to_owned(), arguments(request, provider, startup)));
    let Some(slug) = found.map(|known| known.provider.slug()).or(provider) else {
        return rebuild();
    };
    // Replaying the original pair keeps the declaration's credentials and strips its prefix only once.
    let renamed = MODEL_SET_RENAMES
        .iter()
        .any(|(from, to)| (provider, slug) == (Some(<&str>::from(*from)), <&str>::from(*to)));
    if renamed {
        return rebuild();
    }
    let normalized = found.map_or(model, |known| known.model.as_str());
    // Keep a qualified model intact when the adapter itself removes the prefix.
    let qualified = model.split_once('/') == Some((slug, normalized));
    let name = if qualified { model } else { normalized };
    let same = startup.map_or_else(
        || text(request, "custom_llm_provider") == Some(slug),
        |row| declared.is_none_or(|origin| origin == slug) && reusable(row, slug, qualified),
    );
    if deployment.is_none() && name == model && same {
        return None;
    }
    // A bare expansion needs the inferred slug because dispatch cannot read it from the model.
    if provider.is_none() && normalized != model {
        return rebuild();
    }
    Some((name.to_owned(), arguments(request, Some(slug), startup)))
}

// The SDK sends named chat options separately. Keep the remaining kwargs literal, outside the config environment resolver.
pub(in crate::app::inference::router_completion) fn apply_parameters(
    picked: &mut ChatDeployment,
    startup: &ChatDeployment,
    request: &JsonObject,
) -> Result<(), CallError> {
    let routed = EXTRA_BODY_PROVIDERS.contains(&Provider::slug(picked));
    let policy = &mut picked.drop_policy;
    policy.drop_params =
        normalize_drop_params(request.get("drop_params")).or(startup.drop_policy.drop_params);
    let additional = "additional_drop_params";
    policy.additional_drop_params = match request.get(additional) {
        None | Some(Json::Null) => startup.drop_policy.additional_drop_params.clone(),
        Some(list) => text_list(list, additional)
            .map_err(|_error| field_error(additional, "a list of strings"))?,
    };
    let params = &mut picked.request_params;
    params.clone_from(&startup.request_params);
    for (name, slot) in [
        ("extra_body", &mut params.extra_body),
        ("reasoning", &mut params.reasoning),
        ("output_config", &mut params.output_config),
        ("base_model", &mut picked.base_model),
    ] {
        if let Some(value) = request
            .get(name)
            .filter(|given| !matches!(given, Json::Null))
        {
            *slot = Some(value.clone());
        }
    }
    if let Some(value) = text(request, "prompt_cache_retention") {
        params.prompt_cache_retention = Some(value.to_owned());
    }
    if routed && let Some(Json::Object(body)) = &mut params.extra_body {
        let drops = &policy.additional_drop_params;
        body.retain(|key, _| key != "model" && !drops.contains(key));
    }
    Ok(())
}
