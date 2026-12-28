use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiFailure as Failure, handle_llm_api_exception,
};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::failure_logging::route_exit;
use crate::routes::chat::call_hooks::failure::{exception, exception_response};
use crate::routing::routing_budgets::period_inputs;
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::state::ServerState;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::{Section as _, azure_credentials, bedrock_settings};
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::dispatch::llm_passthrough::error::ModelBlockedError;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels as _;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::catalog_queries::CatalogQueries as Queries;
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
use std::{collections::BTreeMap, future::ready, ptr, sync::PoisonError};

use axum::response::Response;
use betterlite_core::operation::embedding::EmbeddingRoute;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::provider_error::ProviderFailure;

use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights;

use super::vertex::{Selected, Settings};
use super::{Dispatch, EmbeddingState, Hooked, NoRules, TracingCallLog, internal_message, render};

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
        let endpoint = route_endpoint("aembedding").unwrap_or("aembedding");
        let legacy = || scope.pick(&executor).ok();
        let picked = match &target {
            Some(context) => admitted(context, model_text.as_deref(), &legacy),
            None => legacy().map(|row| Ok((row.clone(), None))),
        };
        let text = model_text.as_deref().unwrap_or("None");
        ready(picked.ok_or_else(|| ProxyModelNotFoundError::new(endpoint, text, true)))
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
        Ok(Err(raised)) => Err(refusal(state, step, raised, id).await),
        Err(error) => Err(not_found_response(state, &error.detail.error, id)),
    }
}

type Step<'call> = Option<(&'call Arc<ServerState>, &'call Hooked)>;
async fn refusal(state: &EmbeddingState, step: Step<'_>, raised: Failure, id: &str) -> Response {
    let redactor = &state.executor.redactor;
    let Some((server, hooked)) = step else {
        return internal_message(&raised.to_string(), id, None, redactor);
    };
    let sections = &server.config.sections;
    let include = sections.error_body_call_id.include_call_id_in_error_body;
    let exit = match route_exit(&state.failure, server).await {
        Ok(exit) => exit,
        Err(error) => return exception_response(&exception(error.to_string(), 500), None, include),
    };
    let call = FailureCall {
        key: &hooked.hooks.key,
        data: hooked.data.clone(),
        call_id: Some(id),
        model_id: None,
        version: None,
        redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: sections.detailed_timing,
        logging: Some(exit.logging(&hooked.logging)),
    };
    let answer = Box::pin(handle_llm_api_exception(raised, call, &exit.proxy_logging)).await;
    answer.response(include)
}
fn not_found_response(state: &EmbeddingState, detail: &str, id: &str) -> Response {
    let message = state.executor.redactor.redact_internal_details(detail);
    let route = EmbeddingRoute {
        failure: ProviderFailure {
            status: ProxyModelNotFoundError::STATUS.as_u16(),
            error_type: String::from("invalid_request_error"),
            param: None,
        },
        message: message.clone(),
        upstream_headers: None,
    };
    render(route, id, None, Some(message))
}
type Pick = Result<(ChatDeployment, Option<Settings>), Failure>;
struct Selection {
    server: Arc<ServerState>,
    grants: KeyGrants,
    team_id: Option<String>,
    saved: Option<JsonValue>,
}
fn identity((server, hook): (&Arc<ServerState>, &Hooked)) -> Selection {
    let saved = hook.data.get("_router_weights").cloned();
    let key = GrantToken::of(&hook.hooks.key);
    let grants = KeyGrants {
        models: key.models,
        team_models: key.team_models,
    };
    Selection {
        server: Arc::clone(server),
        grants,
        team_id: key.team_id,
        saved,
    }
}
fn admitted<'chat>(
    context: &Selection,
    model: Option<&str>,
    legacy: &dyn Fn() -> Option<&'chat ChatDeployment>,
) -> Option<Pick> {
    let server = &context.server;
    let Some(router) = server.shared.router.get() else {
        let row = legacy()?;
        return Some(Ok((row.clone(), startup_settings(server, row))));
    };
    let team = context.team_id.as_deref();
    if let Some(name) = model.filter(|name| !name.is_empty())
        && server.shared.router_views.all_blocked(name, team)
    {
        let error = ModelBlockedError {
            model: name.to_owned(),
        };
        return Some(Err(Failure::from(Raised {
            status: Some(ModelBlockedError::STATUS.as_u16()),
            message: error.to_string(),
        })));
    }
    let requested = model.unwrap_or("None");
    let target = router.aliases.get(requested);
    let group = target.and_then(AliasTarget::resolved).unwrap_or(requested);
    let view = router.catalog_snapshot();
    let rows = all_deployments(&view, group, team);
    if !has_adapter(server, group, team, &rows) {
        return Some(Ok((legacy()?.clone(), None)));
    }
    let request = Filter {
        model: group,
        deployments: &rows,
        metadata: Some(&context.grants),
        litellm_metadata: None,
        team_id: team,
    };
    let scoped = context.saved.as_ref().and_then(|all| all.get(group));
    installed(server, scoped, (&request, &router.catalog_queries(&view)))
}
fn has_adapter(server: &ServerState, group: &str, team: Option<&str>, rows: &[Spec]) -> bool {
    let chat = &server.executor;
    let catalog = &chat.model_cost.load().catalog;
    let info = &server.config.sections.model_info_v1.deployments;
    let startup = chat.deployments.iter().zip(info).any(|(row, meta)| {
        let alias = meta.team_public_model_name.as_deref();
        let public = team.is_some() && team == meta.team_id.as_deref() && alias == Some(group);
        (public || row.model_group == group) && Adapter::select(row, catalog).is_some()
    });
    startup
        || rows.iter().any(|row| {
            let name = litellm_model(row);
            let custom = parameter(&row.litellm_params, "custom_llm_provider");
            let full = custom.map(|provider| format!("{provider}/{name}"));
            Adapter::named(full.as_deref().unwrap_or(name), catalog).is_some()
        })
}
fn startup_settings(server: &ServerState, row: &ChatDeployment) -> Option<Settings> {
    Adapter::select(row, &server.executor.model_cost.load().catalog)?;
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
    let allowed = filter_by_access_groups(request, query.access_groups, &query.lookup)
        .inspect_err(|error| tracing::warn!(%error, "invalid embedding access groups"))
        .ok()?;
    let (now, zones) = period_inputs(server);
    let eligible = match reserved_deployments(group, &allowed, request.team_id, now, &zones) {
        Ok(available) => without_blocked(available),
        Err(error) => {
            let message = chat.redactor.redact_internal_details(&error.to_string());
            return Some(Err(Failure::from(Raised {
                status: Some(400),
                message,
            })));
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
            Some(Err(Failure::from(exception(reason.to_owned(), 500))))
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
