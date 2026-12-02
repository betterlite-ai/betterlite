use axum::response::Response;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_context::cloud_storage::is_managed_cloud_storage_uri;
use betterlite_core::api::file_content_route::{
    ContentLifecycleError, ErrorEnvelope, ProviderHints, raised_envelope,
};
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingOutcome, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_stream_logging::handler::{
    ResolvedStreamingParams, StreamingParamsCall, resolve_streaming_params,
    should_stream_file_content,
};
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::{
    MANAGED_FILE_ID_PREFIX, validate_managed_id,
};
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_core::api::request_body::JsonObject as RequestObject;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use http::request::Parts;

use self::answer::{buffered, open_answered, refuse};
use self::support::{
    NoProviders, initial_data, model_hints, pre_call_envelope, routing_envelope, team_expansion,
};
use super::key::ContentKey;
use super::ports::OpenCall;
use super::state::{Caller, FileContentState};
use crate::api::provider_hints::{provider_from_body, provider_from_headers, provider_from_query};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallInput;

mod answer;
mod stream;
mod support;

// what the handler and the body decoder settled before the lifecycle runs
pub(super) struct ContentRequest<'request> {
    pub(super) file_id: &'request str,
    pub(super) path_provider: Option<&'request str>,
    pub(super) parts: &'request Parts,
    pub(super) body: &'request RequestObject,
}

// the provider that answers the call and the routing outcome that chose it
pub(super) struct Chosen<'chosen> {
    pub(super) provider: &'chosen str,
    pub(super) outcome: &'chosen RoutingOutcome,
}

pub(super) async fn run<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    request: ContentRequest<'_>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let mut data = match prepare(state, caller, &request).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let provider = match provider_hint(request.path_provider, request.parts, request.body) {
        Ok(provider) => provider,
        Err(envelope) => return refuse(state, caller, &data, envelope).await,
    };
    if let Some(failure) = lifecycle(request.file_id) {
        return refuse(state, caller, &data, failure.envelope()).await;
    }
    route(state, caller, &mut data, &request, &provider).await
}

// B1021's managed-id requirement runs before the pre-call step, so a rejected id never reaches the hook object
async fn prepare<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    request: &ContentRequest<'_>,
) -> Result<JsonObject, Response>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let mut data = initial_data(request.file_id);
    if let Err(error) = validate_managed_id(
        state.require_managed_files,
        Some(request.file_id),
        ResourceKind::File,
        state.managed_files.as_deref(),
        caller.principal,
    )
    .await
    {
        let envelope = raised_envelope(error.status(), error.to_string());
        return Err(refuse(state, caller, &support::decision_map(&data), envelope).await);
    }
    let key = ContentKey;
    let input = PreCallInput {
        data: std::mem::take(&mut data),
        request: request.parts,
        key: &key,
        route_type: RouteType::FileContent,
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    match state.pre_call.pre_call(input).await {
        Ok(output) => Ok(support::decision_map(&output.data)),
        Err(error) => {
            let held = support::decision_map(&error.data);
            let envelope = pre_call_envelope(&error.failure);
            Err(refuse(state, caller, &held, envelope).await)
        }
    }
}

// the two ids the MIT proxy refuses before routing: a unified id has no hook, a raw cloud URI no managed owner
fn lifecycle(file_id: &str) -> Option<ContentLifecycleError> {
    if is_base64_encoded_unified_id(file_id, MANAGED_FILE_ID_PREFIX).is_some() {
        return Some(ContentLifecycleError::ManagedHookMissing);
    }
    if is_managed_cloud_storage_uri(file_id) {
        return Some(ContentLifecycleError::RawStorageUri);
    }
    None
}

async fn route<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    request: &ContentRequest<'_>,
    provider: &str,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let outcome = match grant(state, caller, data, request).await {
        Ok(outcome) => outcome,
        Err(response) => return response,
    };
    if !outcome.use_model_routing {
        if let Err(response) = apply_team(state, caller, data, provider).await {
            return response;
        }
    }
    let chosen = Chosen {
        provider,
        outcome: &outcome,
    };
    let resolved = match stream_params(state, caller, data, request, &chosen).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    if should_stream_file_content(Some(resolved.provider.as_str())) {
        return streamed(state, caller, resolved, &outcome).await;
    }
    buffered(state, caller, data, request.file_id, &chosen).await
}

async fn grant<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &JsonObject,
    request: &ContentRequest<'_>,
) -> Result<RoutingOutcome, Response>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let hints = model_hints(request.parts, request.body);
    let routing = RoutingRequest {
        file_id: request.file_id,
        hints: &hints,
        check_file_id_encoding: true,
    };
    match handle_model_based_routing(
        state.catalog.as_deref(),
        state.grants.as_ref(),
        &routing,
        caller.principal,
    )
    .await
    {
        Ok(outcome) => Ok(outcome),
        Err(error) => Err(refuse(state, caller, data, routing_envelope(&error)).await),
    }
}

// get_credentials_for_model fills the provider's credentials in place; a failure is the handler's 500
async fn apply_team<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    provider: &str,
) -> Result<(), Response> {
    let providers = NoProviders;
    let credentials = CredentialSnapshot::new(Vec::new());
    let expansion = team_expansion(&providers, &credentials);
    match apply_team_credentials(
        data,
        state.catalog.as_deref(),
        caller.principal,
        provider,
        &expansion,
    ) {
        Ok(()) => Ok(()),
        Err(error) => {
            let envelope = raised_envelope(500, error.to_string());
            Err(refuse(state, caller, data, envelope).await)
        }
    }
}

async fn stream_params<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &JsonObject,
    request: &ContentRequest<'_>,
    chosen: &Chosen<'_>,
) -> Result<ResolvedStreamingParams, Response> {
    let call = StreamingParamsCall {
        custom_llm_provider: chosen.provider,
        file_id: request.file_id,
        data,
        should_route: chosen.outcome.use_model_routing,
        original_file_id: chosen.outcome.original_file_id.as_deref(),
        credentials: chosen.outcome.credentials.as_ref(),
    };
    match resolve_streaming_params(&call) {
        Ok(resolved) => Ok(resolved),
        Err(error) => {
            let envelope = raised_envelope(500, error.to_string());
            Err(refuse(state, caller, data, envelope).await)
        }
    }
}

// the streaming helper's provider decides the call, and ?stream never does
async fn streamed<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    resolved: ResolvedStreamingParams,
    outcome: &RoutingOutcome,
) -> Response {
    tracing::debug!(
        custom_llm_provider = resolved.provider.as_str(),
        original_file_id = outcome.original_file_id.as_deref().unwrap_or_default(),
        file_id = resolved.file_id.as_str(),
        model_used = outcome.model.as_deref().unwrap_or_default(),
        "Using streaming file content helper"
    );
    let failure_data = resolved.data.clone();
    let call = OpenCall {
        file_id: resolved.file_id,
        provider: resolved.provider,
        data: resolved.data,
        stream: true,
        trusted: resolved.trusted_credentials,
    };
    open_answered(state, caller, call, failure_data).await
}

fn provider_hint(
    path_provider: Option<&str>,
    parts: &Parts,
    body: &RequestObject,
) -> Result<String, ErrorEnvelope> {
    let header = provider_from_headers(parts.headers);
    let query = provider_from_query(parts.uri.query());
    let hints = ProviderHints {
        path: path_provider,
        header: header.as_deref(),
        query: query.as_deref(),
        body: provider_from_body(body),
    };
    hints
        .provider()
        .map(str::to_owned)
        .map_err(|error| raised_envelope(400, error.to_string()))
}
