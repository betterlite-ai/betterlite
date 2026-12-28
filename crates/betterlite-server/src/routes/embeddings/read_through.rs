use super::failed::pre_call_failed;
use crate::api::request_intake::IntakeCaller;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::routes::chat::call_hooks::failure::{exception, exception_response};
use crate::routing::routing_budgets::period_inputs;
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::state::ServerState;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::{Section as _, azure_credentials, bedrock_settings};
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::catalog_queries::CatalogQueries as Queries;
use betterlite_router::cooldown_state::filter::all_blocked;
use betterlite_router::deployment_catalog::scope::{all_deployments, litellm_model};
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::{alias::AliasTarget, fields::text as parameter};
use betterlite_router::model_group_usage::access_filter::{
    AccessFilterRequest as Filter, KeyGrants, filter_by_access_groups,
};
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
use super::{Dispatch, EmbeddingState, Hooked, NoRules, TracingCallLog, render};

pub(super) struct NotFound {
    pub(super) message: String,
}

pub(super) async fn route(
    state: &mut EmbeddingState,
    model: Option<&str>,
    caller: &IntakeCaller,
    hooked: Option<&Hooked>,
    id: &str,
) -> Result<ChatDeployment, Response> {
    let model_text = model.map(str::to_owned);
    let scope = router_weights::scope(caller, model).await;
    let executor = Arc::clone(&state.executor);
    let step = caller.server.as_ref().zip(hooked);
    let target = step.map(identity);
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        let scoped = Arc::clone(&scope);
        let current = target.clone();
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let endpoint = route_endpoint("aembedding").unwrap_or("aembedding");
            let legacy = || scoped.pick(&shared_executor).ok();
            let picked = match current {
                Some(context) => admitted(context, text, &legacy),
                None => legacy().map(|row| Ok((row.clone(), None))),
            };
            picked.ok_or_else(|| ProxyModelNotFoundError::new(endpoint, text, true))
        }
    };
    let read_through = state.read_through.as_deref();
    match route_with_read_through(model, read_through, attempt).await {
        Ok(Ok((row, options))) => {
            if let Some((server, settings)) = caller.server.as_ref().zip(options) {
                let log = Arc::new(TracingCallLog);
                let bound = Dispatch::new(vec![row.clone()], Arc::new(NoRules), log);
                state.dispatch = Arc::new(bound);
                state.calls = Arc::new(Selected(state.clone(), Arc::clone(server), settings));
            }
            Ok(row)
        }
        Ok(Err(raised)) => Err(refusal(state, step, raised).await),
        Err(error) => {
            let redactor = &state.executor.redactor;
            let message = redactor.redact_internal_details(&error.detail.error);
            Err(not_found_response(NotFound { message }, id))
        }
    }
}
type Step<'call> = Option<(&'call Arc<ServerState>, &'call Hooked)>;
async fn refusal(state: &EmbeddingState, step: Step<'_>, raised: Box<ProxyException>) -> Response {
    let Some((server, hooked)) = step else {
        return exception_response(&raised, None, false);
    };
    let failure = PreCallFailure::Proxy(raised);
    let data = hooked.data.clone();
    let error = PreCallError { failure, data };
    pre_call_failed(state, error, &hooked.hooks.key, server).await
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
type Pick = Result<(ChatDeployment, Option<Settings>), Box<ProxyException>>;
type Selection = (Arc<ServerState>, GrantToken, Option<JsonValue>);
fn identity((server, hook): (&Arc<ServerState>, &Hooked)) -> Selection {
    let saved = hook.data.get("_router_weights").cloned();
    let key = GrantToken::of(&hook.hooks.key);
    (Arc::clone(server), key, saved)
}
fn admitted<'chat>(
    (server, key, saved): Selection,
    requested: &str,
    legacy: &dyn Fn() -> Option<&'chat ChatDeployment>,
) -> Option<Pick> {
    let chat = &server.executor;
    let catalog = &chat.model_cost.load().catalog;
    let Some(router) = server.shared.router.get() else {
        let row = legacy()?;
        let settings = Adapter::select(row, catalog).and_then(|_| startup_settings(&server, row));
        return Some(Ok((row.clone(), settings)));
    };
    let team = key.team_id.as_deref();
    let target = router.aliases.get(requested);
    let group = target.and_then(AliasTarget::resolved).unwrap_or(requested);
    let info = &server.config.sections.model_info_v1.deployments;
    let startup = chat.deployments.iter().zip(info).any(|(row, meta)| {
        let alias = meta.team_public_model_name.as_deref();
        let public = team.is_some() && team == meta.team_id.as_deref() && alias == Some(group);
        (public || row.model_group == group) && Adapter::select(row, catalog).is_some()
    });
    let view = router.catalog_snapshot();
    let rows = all_deployments(&view, group, team);
    let supported = rows.iter().any(|row| {
        let name = litellm_model(row);
        let custom = parameter(&row.litellm_params, "custom_llm_provider");
        let full = custom.map(|provider| format!("{provider}/{name}"));
        Adapter::named(full.as_deref().unwrap_or(name), catalog).is_some()
    });
    if startup || supported {
        let grants = KeyGrants {
            models: key.models,
            team_models: key.team_models,
        };
        let request = Filter {
            model: group,
            deployments: &rows,
            metadata: Some(&grants),
            litellm_metadata: None,
            team_id: team,
        };
        let scoped = saved.as_ref().and_then(|all| all.get(group));
        return installed(&server, scoped, (&request, &router.catalog_queries(&view)));
    }
    Some(Ok((legacy()?.clone(), None)))
}
fn startup_settings(server: &ServerState, row: &ChatDeployment) -> Option<Settings> {
    let mut rows = server.executor.deployments.iter();
    let index = rows.position(|candidate| ptr::addr_eq(candidate, row))?;
    let config = &server.config;
    let sections = &config.sections;
    let azure = sections.azure_credentials.deployments.get(index)?;
    Some(Settings {
        verify: config.model_list.get(index)?.litellm_params.ssl_verify,
        mock: sections.mock_response.deployments.get(index)?.clone(),
        aws: sections.bedrock_settings.deployments.get(index)?.clone(),
        token: azure.azure_ad_token.clone(),
    })
}
type Pool<'row> = (&'row Filter<'row>, &'row Queries<'row>);
fn installed(server: &ServerState, saved: Option<&JsonValue>, pool: Pool<'_>) -> Option<Pick> {
    let (request, query) = pool;
    let chat = &server.executor;
    let group = request.model;
    let refused = |message, status| Some(Err(Box::new(exception(message, status))));
    if all_blocked(request.deployments) {
        return refused("Model is blocked".to_owned(), 403);
    }
    let allowed = filter_by_access_groups(request, query.access_groups, &query.lookup)
        .inspect_err(|error| tracing::warn!(%error, "invalid embedding access groups"))
        .ok()?;
    let (now, zones) = period_inputs(server);
    let eligible = match reserved_deployments(group, &allowed, request.team_id, now, &zones) {
        Ok(available) => without_blocked(available),
        Err(error) => {
            let message = chat.redactor.redact_internal_details(&error.to_string());
            return refused(message, 400);
        }
    };
    let metrics = weights(&eligible)
        .inspect_err(|error| tracing::warn!(%error, "invalid deployment weight"))
        .ok()?;
    let ids = eligible.iter().map(|row| row.id().unwrap_or_default());
    let weighted: Vec<_> = ids.zip(metrics).collect();
    let scoped = saved.and_then(|value| serde_json::from_value(value.clone()).ok());
    let mut random = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
    let index = select(&weighted, &scoped.unwrap_or_default(), &mut *random).ok()?;
    drop(random);
    match resolve(server, eligible.get(index)?) {
        Ok((row, settings)) => Some(Ok((row, Some(settings)))),
        Err(error) => {
            tracing::warn!(cause = %chat.redactor.redact_internal_details(&error.to_string()));
            let reason = "the embedding deployment could not be decoded";
            refused(reason.to_owned(), 500)
        }
    }
}
type Resolved = Result<(ChatDeployment, Settings), RowError>;
pub(super) fn resolve(server: &ServerState, spec: &Spec) -> Resolved {
    let params = &spec.litellm_params;
    let encoded = serde_json::to_vec(params)?;
    let mock = serde_json::to_vec(&params.get("mock_response"))?;
    let mut decoder = serde_json::Deserializer::from_slice(&encoded);
    let entry = ModelDeployment {
        model_name: spec.model_name.clone(),
        model_info: ModelInfo {
            id: spec.id().map(str::to_owned),
            access_groups: Vec::new(),
        },
        litellm_params: Params::deserialize(&mut decoder)?,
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
        mock: serde_json::from_slice(&mock)?,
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
