use crate::api::llm_api_exception::{self as api, convert::Raised};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::failure_logging::route_exit;
use crate::routing::routing_budgets::period_inputs;
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::state::ServerState;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::{Section as _, azure_credentials, bedrock_settings};
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::dispatch::llm_passthrough::error::ModelBlockedError;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels as _;
use betterlite_models::deployment_filters::get_order_filtered_deployments;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::catalog_queries::CatalogQueries as Queries;
use betterlite_router::deployment_catalog::scope::{all_deployments, litellm_model};
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::{alias::AliasTarget, fields::text as parameter};
use betterlite_router::model_group_usage::access_filter as access;
use betterlite_router::router_core::candidates::{weights, without_blocked};
use betterlite_router::simple_shuffle::scoped::select;
use secrecy::SecretString;
use std::sync::Arc;
use std::{collections::BTreeMap, ptr, sync::PoisonError};

use axum::response::Response;
use betterlite_core::operation::embedding::EmbeddingRoute;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::provider_error::ProviderFailure;

use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights;

use super::vertex::{Selected, Settings};
use super::{Dispatch, Hooked, NoRules, TracingCallLog, internal_message};
use super::{EmbeddingState, render};

pub(super) struct NotFound {
    pub(super) message: String,
}

pub(super) async fn route(
    state: &EmbeddingState,
    model: Option<&str>,
    caller: &IntakeCaller,
    target: Option<Selection>,
) -> Result<Pick, NotFound> {
    let model_text = model.map(str::to_owned);
    let scope = router_weights::scope(caller, model).await;
    let executor = Arc::clone(&state.executor);
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        let scoped = Arc::clone(&scope);
        let current = target.clone();
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let endpoint = route_endpoint("aembedding").unwrap_or("aembedding");
            if let Some(input) = current {
                return admitted(input, shared_model.as_deref().unwrap_or_default(), &scoped)
                    .ok_or_else(|| ProxyModelNotFoundError::new(endpoint, text, true));
            }
            let deployment = scoped
                .pick(&shared_executor)
                .map_err(|_error| ProxyModelNotFoundError::new(endpoint, text, true))?;
            Ok(Ok((deployment.clone(), None)))
        }
    };
    let read_through = state.read_through.as_deref();
    match route_with_read_through(model, read_through, attempt).await {
        Ok(deployment) => Ok(deployment),
        Err(error) => Err(NotFound {
            message: state
                .executor
                .redactor
                .redact_internal_details(&error.detail.error),
        }),
    }
}

pub(super) fn not_found_response(not_found: NotFound, call_id: &str) -> Response {
    let route = EmbeddingRoute {
        failure: ProviderFailure {
            status: ProxyModelNotFoundError::STATUS.as_u16(),
            error_type: String::from("invalid_request_error"),
            param: None,
        },
        message: not_found.message.clone(),
        upstream_headers: None,
    };
    render(route, call_id, None, Some(not_found.message))
}

pub(super) async fn selected(
    state: &mut EmbeddingState,
    model: Option<&str>,
    caller: &IntakeCaller,
    step @ (server, hook): Step<'_>,
    id: &str,
) -> Result<ChatDeployment, Response> {
    let saved = hook.data.get("_router_weights").cloned();
    let target = (Arc::clone(server), GrantToken::of(&hook.hooks.key), saved);
    match route(state, model, caller, Some(target)).await {
        Ok(Ok((row, options))) => {
            if let Some(mut settings) = options {
                if let Some(value) = hook.data.get("mock_response") {
                    let Ok(response) = serde_json::from_value::<Option<_>>(value.clone()) else {
                        let error = Raised {
                            status: Some(400),
                            message: "Invalid mock_response".to_owned(),
                        };
                        return Err(refusal(state, step, error, id).await);
                    };
                    settings.mock = response.or(settings.mock);
                }
                let log = Arc::new(TracingCallLog);
                state.dispatch = Arc::new(Dispatch::new(vec![row.clone()], Arc::new(NoRules), log));
                state.calls = Arc::new(Selected(state.clone(), Arc::clone(server), settings));
            }
            Ok(row)
        }
        Ok(Err(raised)) => Err(refusal(state, step, raised, id).await),
        Err(missing) => Err(not_found_response(missing, id)),
    }
}
type Step<'call> = (&'call Arc<ServerState>, &'call Hooked);
async fn refusal(state: &EmbeddingState, step: Step<'_>, cause: Raised, id: &str) -> Response {
    let (server, hook) = step;
    let (redactor, sections) = (&state.executor.redactor, &server.config.sections);
    let exit = match route_exit(&state.failure, server).await {
        Ok(exit) => exit,
        Err(error) => return internal_message(&error.to_string(), id, None, redactor),
    };
    let call = api::FailureCall {
        key: &hook.hooks.key,
        data: hook.data.clone(),
        call_id: Some(id),
        model_id: None,
        version: Some(env!("CARGO_PKG_VERSION")),
        redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: sections.detailed_timing,
        logging: Some(exit.logging(&hook.logging)),
    };
    let error = api::LlmApiFailure::from(cause);
    let handler = api::handle_llm_api_exception(error, call, &exit.proxy_logging);
    let reply = Box::pin(handler).await;
    reply.response(sections.error_body_call_id.include_call_id_in_error_body)
}
type Pick = Result<(ChatDeployment, Option<Settings>), Raised>;
type Selection = (Arc<ServerState>, GrantToken, Option<JsonValue>);
fn admitted(input: Selection, requested: &str, scope: &router_weights::Scope) -> Option<Pick> {
    let (server, key, saved) = input;
    let legacy = || scope.pick(&server.executor).ok();
    let Some(router) = server.shared.router.get() else {
        let row = legacy()?;
        return Some(Ok((row.clone(), startup_settings(&server, row))));
    };
    let team = key.team_id.as_deref();
    if !requested.is_empty() && server.shared.router_views.all_blocked(requested, team) {
        let model = requested.to_owned();
        let status = Some(ModelBlockedError::STATUS.as_u16());
        let message = ModelBlockedError { model }.to_string();
        return Some(Err(Raised { status, message }));
    }
    let (target, view) = (router.aliases.get(requested), router.catalog_snapshot());
    let group = target.and_then(AliasTarget::resolved).unwrap_or(requested);
    let rows = all_deployments(&view, group, team);
    if !has_adapter(&server, group, team, &rows) {
        return Some(Ok((legacy()?.clone(), None)));
    }
    let grants = access::KeyGrants {
        models: key.models,
        team_models: key.team_models,
    };
    let request = access::AccessFilterRequest {
        model: group,
        deployments: &rows,
        metadata: Some(&grants),
        litellm_metadata: None,
        team_id: team,
    };
    let scoped = saved.as_ref().and_then(|all| all.get(group));
    installed(&server, scoped, (&request, &router.catalog_queries(&view)))
}
fn has_adapter(server: &ServerState, group: &str, team: Option<&str>, rows: &[Spec]) -> bool {
    let chat = &server.executor;
    let info = &server.config.sections.model_info_v1.deployments;
    let startup = chat.deployments.iter().zip(info).any(|(row, meta)| {
        let alias = meta.team_public_model_name.as_deref();
        let public = team.is_some() && team == meta.team_id.as_deref() && alias == Some(group);
        (public || row.model_group == group) && Adapter::select(row, &chat.model_cost).is_some()
    });
    startup
        || rows.iter().any(|row| {
            let name = litellm_model(row);
            let custom = parameter(&row.litellm_params, "custom_llm_provider");
            let full = custom.map(|provider| format!("{provider}/{name}"));
            Adapter::named(full.as_deref().unwrap_or(name), &chat.model_cost).is_some()
        })
}
fn startup_settings(server: &ServerState, row: &ChatDeployment) -> Option<Settings> {
    Adapter::select(row, &server.executor.model_cost)?;
    let mut rows = server.executor.deployments.iter();
    let index = rows.position(|candidate| ptr::addr_eq(candidate, row))?;
    let (config, sections) = (&server.config, &server.config.sections);
    let azure = sections.azure_credentials.deployments.get(index)?;
    Some(Settings {
        verify: config.model_list.get(index)?.litellm_params.ssl_verify,
        mock: sections.mock_response.deployments.get(index)?.clone(),
        aws: sections.bedrock_settings.deployments.get(index)?.clone(),
        token: azure.azure_ad_token.clone(),
    })
}
type Pool<'row> = (&'row access::AccessFilterRequest<'row>, &'row Queries<'row>);
fn installed(server: &ServerState, saved: Option<&JsonValue>, pool: Pool<'_>) -> Option<Pick> {
    let ((request, query), chat) = (pool, &server.executor);
    let refused = |status, message| Some(Err(Raised { status, message }));
    let allowed = access::filter_by_access_groups(request, query.access_groups, &query.lookup)
        .inspect_err(|error| tracing::warn!(%error, "invalid embedding access groups"))
        .ok()?;
    let (now, zones) = period_inputs(server);
    let open = match reserved_deployments(request.model, &allowed, request.team_id, now, &zones) {
        Ok(available) => get_order_filtered_deployments(without_blocked(available), None),
        Err(error) => {
            let message = chat.redactor.redact_internal_details(&error.to_string());
            return refused(Some(400), message);
        }
    };
    let metrics = weights(&open)
        .inspect_err(|error| tracing::warn!(%error, "invalid deployment weight"))
        .ok()?;
    let ids = open.iter().map(|row| row.id().unwrap_or_default());
    let weighted: Vec<_> = ids.zip(metrics).collect();
    let scoped = saved.and_then(|value| serde_json::from_value(value.clone()).ok());
    let mut random = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
    let index = select(&weighted, &scoped.unwrap_or_default(), &mut *random).ok()?;
    drop(random);
    match resolve(server, open.get(index)?) {
        Ok((row, settings)) => Some(Ok((row, Some(settings)))),
        Err(error) => {
            tracing::warn!(cause = %chat.redactor.redact_internal_details(&error.to_string()));
            let message = "the embedding deployment could not be decoded".to_owned();
            refused(Some(500), message)
        }
    }
}
type Resolved = Result<(ChatDeployment, Settings), RowError>;
pub(super) fn resolve(server: &ServerState, spec: &Spec) -> Resolved {
    let params = &spec.litellm_params;
    let encoded = serde_json::to_vec(params)?;
    let entry = ModelDeployment {
        model_name: spec.model_name.clone(),
        model_info: ModelInfo {
            id: spec.id().map(str::to_owned),
            access_groups: Vec::new(),
        },
        litellm_params: Params::deserialize(&mut serde_json::Deserializer::from_slice(&encoded))?,
    };
    let azure_api = Arc::clone(&server.azure_runtime.composition);
    let costs = Arc::clone(&server.executor.model_cost);
    let mut env = server.shared.environment.clone();
    // RowInputs inherits ConfigLoader's normalized policy through OpenAiDefaults.
    env.remove("LITELLM_DROP_PARAMS");
    let inputs = RowInputs::new(&server.config, env, costs, azure_api);
    let deployment = inputs.resolve(&entry, params)?;
    let document = serde_json::to_vec(&BTreeMap::from([("model_list", [spec.to_json()])]))?;
    let lookup = &inputs.environment;
    let mut aws = serde_json::from_slice::<bedrock_settings::Raw>(&document)?.convert(lookup)?;
    let mut azure = serde_json::from_slice::<azure_credentials::Raw>(&document)?.convert(lookup)?;
    let settings = Settings {
        verify: entry.litellm_params.ssl_verify,
        mock: serde_json::from_slice(&serde_json::to_vec(&params.get("mock_response"))?)?,
        aws: aws.deployments.pop().unwrap_or_default(),
        token: azure.deployments.pop().and_then(|auth| auth.azure_ad_token),
    };
    Ok((deployment, settings))
}
// Direct deserialization keeps fractional timeouts numeric under serde_json's arbitrary_precision.
#[derive(serde::Deserialize)]
#[serde(remote = "LiteLlmParams")]
struct Params {
    ssl_verify: Option<bool>,
    model: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    api_version: Option<String>,
    timeout: Option<f64>,
    stream_timeout: Option<f64>,
    max_retries: Option<u32>,
    rpm: Option<u32>,
    tpm: Option<u32>,
    weight: Option<u32>,
}
