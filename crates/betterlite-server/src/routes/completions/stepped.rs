use std::collections::{BTreeMap, VecDeque};
use std::slice::from_mut;
use std::time::Instant;

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_request::CUSTOM_PROMPT_PARAMS;
use indexmap::IndexMap;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_with::{DefaultOnNull, OneOrMany, serde_as};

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
use super::{CompletionState, read_through};

const TEXT_CONTROLS: &str = "timeout max_retries base_model provider_specific_header \
    provider_affinity_header session_id litellm_session_id metadata litellm_metadata";

pub(super) struct StepRequest<'req> {
    pub(super) body: &'req [u8],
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
    let controls = CUSTOM_PROMPT_PARAMS
        .into_iter()
        .chain(TEXT_CONTROLS.split_whitespace());
    let mut fields = provider_body(&request.data, &hooked.data, controls);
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
    let encoded = match encode_fields(request.body, fields) {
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
    Box::pin(cached_call(state, parsed, &deployment, call)).await
}

mod tests;

type Names = IndexMap<String, IgnoredAny>;

#[derive(Deserialize)]
struct Scope {
    #[serde(default)]
    custom_llm_provider: String,
    extra_headers: Option<Names>,
}

#[serde_as]
#[derive(Default, Deserialize)]
struct HeaderOrder {
    headers: Option<Names>,
    extra_headers: Option<Names>,
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull<OneOrMany<_>>")]
    provider_specific_header: Vec<Scope>,
}

#[derive(Serialize)]
struct OrderedInput {
    #[serde(flatten)]
    fields: JsonMap,
    #[serde(flatten)]
    ordered: IndexMap<&'static str, Json>,
}

// Only names come from the original body. A hook can edit, add or delete the values.
fn encode_fields(body: &[u8], mut fields: JsonMap) -> Result<Vec<u8>, serde_json::Error> {
    let order = serde_json::from_slice::<HeaderOrder>(body).unwrap_or_default();
    let mut ordered = IndexMap::new();
    for (name, names) in [
        ("headers", order.headers),
        ("extra_headers", order.extra_headers),
    ] {
        if let Some(value) = fields.remove(name) {
            let mut edited = serde_json::from_value(value)?;
            restore_order(&mut edited, names.as_ref());
            ordered.insert(name, edited);
        }
    }
    let key = "provider_specific_header";
    if let Some(raw) = fields.remove(key) {
        let mut scopes = serde_json::from_value(raw)?;
        let entries = if let Json::List(items) = &mut scopes {
            items.as_mut_slice()
        } else {
            from_mut(&mut scopes)
        };
        restore_scopes(entries, order.provider_specific_header);
        ordered.insert(key, scopes);
    }
    serde_json::to_vec(&OrderedInput { fields, ordered })
}

fn restore_scopes(entries: &mut [Json], originals: Vec<Scope>) {
    let mut by_provider: BTreeMap<String, VecDeque<Option<Names>>> = BTreeMap::new();
    for original in originals {
        by_provider
            .entry(original.custom_llm_provider)
            .or_default()
            .push_back(original.extra_headers);
    }
    for entry in entries {
        if let Json::Object(map) = entry
            && let Some(Json::Text(provider)) = map.get("custom_llm_provider")
            && let Some(scopes) = by_provider.get_mut(provider)
            && let Some(names) = scopes.pop_front()
            && let Some(headers) = map.get_mut("extra_headers")
        {
            restore_order(headers, names.as_ref());
        }
    }
}

fn restore_order(value: &mut Json, names: Option<&Names>) {
    if let Json::Object(entries) = value
        && let Some(original) = names
    {
        entries.sort_by_cached_key(|key, _| original.get_index_of(key).unwrap_or(usize::MAX));
    }
}
