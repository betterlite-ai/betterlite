use betterlite_auth::auth_model_lists::parameters::CREDENTIAL_FIELDS;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::structured::SensitiveDataMasker;

use super::error::{LlmPassthroughError, ModelBlockedError};
use super::route::{PassthroughRoute, PassthroughRouteInput, plan_passthrough_route};
use crate::api::passthrough_call::{PassthroughCallArgs, PassthroughReply};
use crate::api::user_router_ports::UserConfigRefusal;
use crate::api::video_router_calls::route::VideoRouteView;
use crate::operation::llm_passthrough::LlmPassthroughRequest;

// The settings the router accepts as per-request kwargs, in LiteLLM's order
const OVERRIDE_KEYS: [&str; 8] = [
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
    "num_retries",
    "timeout",
    "model_group_retry_policy",
    "routing_strategy",
    "enable_tag_filtering",
];

const USER_CONFIG: &str = "user_config";

// ROUTE_ENDPOINT_MAPPING has no entry for the passthrough route type, so the type is the name
const ROUTE_NAME: &str = "allm_passthrough_route";

pub async fn execute(
    request: LlmPassthroughRequest,
) -> Result<PassthroughReply, LlmPassthroughError> {
    let mut args = request.args;
    let input = request.route;
    let view = request.view.as_deref();
    let plan = plan_passthrough_route(&input, view, request.blocked.as_ref());
    if plan == PassthroughRoute::UserConfig
        || args.custom_llm_provider.as_deref() == Some("gigachat")
    {
        sanitize_body(&mut args);
    }
    merge_overrides(&mut args, &input);
    let port = match plan {
        PassthroughRoute::UserConfig => {
            let config = take_user_config(&mut args.extra)?;
            request.user_router.for_config(config).await?
        }
        PassthroughRoute::Blocked => {
            return Err(LlmPassthroughError::Blocked(ModelBlockedError {
                model: input.model,
            }));
        }
        PassthroughRoute::NotFound => {
            let name = route_endpoint(ROUTE_NAME).unwrap_or(ROUTE_NAME);
            let error = ProxyModelNotFoundError::new(name, &input.model, true);
            return Err(LlmPassthroughError::NotFound(error));
        }
        PassthroughRoute::Router {
            specific_deployment,
        } => {
            let router = request.router.ok_or(LlmPassthroughError::RouterMissing)?;
            router_args(&mut args, &input, view, specific_deployment);
            router
        }
        PassthroughRoute::Direct => request.direct,
    };
    port.call(*args).await.map_err(LlmPassthroughError::Call)
}

// _route_user_config_request pops the config; the pipeline puts every unnamed data key in extra, where the flag saw it
fn take_user_config(extra: &mut Object) -> Result<Json, UserConfigRefusal> {
    let document = extra.remove(USER_CONFIG).unwrap_or(JsonValue::Null);
    serde_json::from_value::<Json>(document).map_err(|error| UserConfigRefusal::Invalid {
        message: error.to_string(),
        param: Some(String::from(USER_CONFIG)),
    })
}

// The handler duplicates user_config in the upstream JSON. Only the router may read its credentials.
fn sanitize_body(args: &mut PassthroughCallArgs) {
    if let Some(config) = args
        .json
        .as_mut()
        .and_then(|body| body.get_mut(USER_CONFIG))
    {
        let masker = SensitiveDataMasker::with_patterns(
            ["apikey", "headers", "cookies", "passwd", "secrets", "keys"],
            ["cost"],
        );
        strip_credentials(config, &masker);
    }
}

fn strip_credentials(value: &mut JsonValue, masker: &SensitiveDataMasker) {
    match value {
        JsonValue::Object(fields) => {
            fields.retain(|name, _| {
                !CREDENTIAL_FIELDS.contains(&name.as_str()) && !masker.is_sensitive_key(name, &[])
            });
            for child in fields.values_mut() {
                strip_credentials(child, masker);
            }
        }
        JsonValue::Array(items) => {
            for child in items {
                strip_credentials(child, masker);
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::String(_) | JsonValue::Number(_) => {}
    }
}

// The router_settings_override branch never runs for a call that carries api_key, api_base or user_config
fn merge_overrides(args: &mut PassthroughCallArgs, input: &PassthroughRouteInput) {
    if input.has_api_key_or_base.0 || input.has_user_config.0 {
        return;
    }
    let Some(settings) = &input.router_settings_override else {
        return;
    };
    for key in OVERRIDE_KEYS {
        if let Some(value) = settings.get(key)
            && !args.extra.contains_key(key)
        {
            args.extra.insert(String::from(key), value.clone());
        }
    }
}

fn router_args(
    args: &mut PassthroughCallArgs,
    input: &PassthroughRouteInput,
    view: Option<&(dyn VideoRouteView + Send + Sync)>,
    specific_deployment: bool,
) {
    // The team mapping runs only where LiteLLM reaches the router, never on the api_key or override branches
    if input.router_settings_override.is_none()
        && !input.has_api_key_or_base.0
        && let Some(router_view) = view
        && let Some(team_id) = input.team_id.as_deref()
        && let Some(mapped) = router_view.map_team_model(&input.model, team_id)
    {
        args.model = mapped;
    }
    if specific_deployment {
        args.extra
            .insert(String::from("specific_deployment"), JsonValue::Bool(true));
    }
}
