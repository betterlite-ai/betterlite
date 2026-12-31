use std::time::Instant;

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::overrides;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_request::CUSTOM_PROMPT_PARAMS;
use betterlite_provider::hosted_platform_dispatch::gateway::HostedPlatform;
use betterlite_provider::provider::{Adapter as _, Provider};
use indexmap::IndexMap;

use crate::api::request_intake::IntakeCaller;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::failure::{exception, exception_response};
use crate::routes::chat::call_hooks::{RouteCall, RouteHooks};
use crate::routes::chat::provider_fields::provider_body;

use super::cached::cached_call;
use super::error::{internal_failure, render, request_failure};
use super::failed::pre_call_failed;
use super::options::parse_input;
use super::{CompletionEndpoint, CompletionState, read_through};

const TEXT_CONTROLS: &str = "timeout max_retries base_model provider_specific_header \
    provider_affinity_header session_id litellm_session_id metadata litellm_metadata";

pub(super) struct StepRequest<'req> {
    pub(super) parts: &'req Parts,
    pub(super) path_model: Option<String>,
    pub(super) data: JsonMap,
    pub(super) started: Instant,
}

pub(super) async fn stepped_completion(
    state: &CompletionState,
    request: StepRequest<'_>,
    caller: &IntakeCaller,
) -> Response {
    let include = state.include_call_id;
    let hooks = match RouteHooks::new(&state.state, caller, CallType::AtextCompletion) {
        Ok(hooks) => hooks,
        Err(error) => return exception_response(&exception(error.to_string(), 500), None, include),
    };
    let input = PreCallInput {
        data: request.data.clone(),
        request: request.parts,
        key: &hooks.key,
        route_type: RouteType::TextCompletion,
        version: None,
        model: request.path_model.as_deref(),
        skip_guardrails: false,
    };
    let outcome = state.step.pre_call(input).await;
    match outcome {
        Ok(output) => Box::pin(routed_completion(state, request, hooks, output, caller)).await,
        Err(error) => {
            let path = request.parts.uri.path();
            Box::pin(pre_call_failed(state, error, &hooks.key, path)).await
        }
    }
}

// the typed request read from the step's data, so hook edits reach the provider, routed on the model the step hands back
async fn routed_completion(
    state: &CompletionState,
    request: StepRequest<'_>,
    hooks: RouteHooks,
    output: PreCallOutput,
    caller: &IntakeCaller,
) -> Response {
    let include = state.include_call_id;
    let (call_id, hooked) = hooks.attach(output);
    let model = hooked.data.get("model").and_then(JsonValue::as_str);
    let deployment = match read_through::route(&state.state, model, caller).await {
        Ok(deployment) => deployment,
        Err(answer) => return render(&answer, Some(&call_id), include),
    };
    // the callbacks keep the request data, and the cache and the provider read it with the defaults merged
    let kwargs = with_text_defaults(hooked.data.clone(), &deployment);
    let controls = CUSTOM_PROMPT_PARAMS
        .into_iter()
        .chain(TEXT_CONTROLS.split_whitespace());
    let mut fields = provider_body(&request.data, &kwargs, controls);
    // The request overrides the deployment default, but the global flag always enables dropping.
    let call_drop = match fields.get("drop_params") {
        None | Some(JsonValue::Null) => deployment.drop_policy.drop_params.unwrap_or(false),
        Some(JsonValue::Bool(flag)) => *flag,
        Some(_other) => {
            let error = exception(String::from("drop_params must be a boolean"), 400);
            return exception_response(&error, Some(&call_id), include);
        }
    };
    let drop_params = deployment.global_drop_params || call_drop;
    // Intake controls travel with the request but are outside the text endpoint's parameter list.
    let intake = ["ttl", "drop_params"].map(|key| fields.remove_entry(key));
    let encoded = match serde_json::to_vec(&fields) {
        Ok(encoded) => encoded,
        Err(error) => return internal_failure(&error.to_string(), &call_id, include),
    };
    let mut parsed = match parse_input(&encoded, drop_params) {
        Ok(parsed) => parsed,
        Err(error) => return request_failure(&error, &encoded, &call_id, include),
    };
    parsed.passthrough.extend(intake.into_iter().flatten());
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: include,
        stepped: Some(hooked),
        exit: None,
    };
    Box::pin(cached_call(state, parsed, &deployment, call, &kwargs)).await
}

fn with_text_defaults(data: JsonMap, deployment: &ChatDeployment) -> JsonMap {
    let mut kwargs: IndexMap<_, _> = data.into_iter().collect();
    deployment.request_params.text.fill(&mut kwargs);
    kwargs.into_iter().collect()
}

pub(super) fn fill(
    kwargs: &mut IndexMap<String, JsonValue>,
    deployment: &ChatDeployment,
    endpoint: CompletionEndpoint,
) {
    deployment.request_params.text.fill(kwargs);
    if endpoint == CompletionEndpoint::Chat {
        // Guided decoding builds a body before chat defaults run, so start with the router's effective body.
        if kwargs.get("extra_body").is_none_or(JsonValue::is_null)
            && let Some(extra) = &deployment.request_params.extra_body
            && let Ok(value) = serde_json::to_value(extra)
        {
            kwargs.insert(String::from("extra_body"), value);
        }
        let direct = kwargs
            .shift_remove("base_model")
            .filter(JsonValue::is_string);
        let provider = Provider::slug(deployment);
        overrides::stage_openai(
            kwargs,
            provider,
            &deployment.drop_policy.additional_drop_params,
        );
        if (provider == "azure" || HostedPlatform::from_slug(provider).is_some())
            && let Some(base) = direct.or_else(|| match &deployment.base_model {
                Some(Json::Text(name)) => Some(JsonValue::from(name.clone())),
                Some(_) | None => kwargs.get("model_info")?.get("base_model").cloned(),
            })
        {
            kwargs.insert(String::from("base_model"), base);
        }
    }
}
