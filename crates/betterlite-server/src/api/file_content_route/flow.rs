use axum::response::Response;
use betterlite_core::api::file_content_route::{ErrorEnvelope, ProviderHints};
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{ModelGrant, RoutingOutcome};
use betterlite_core::api::file_stream_logging::handler::{
    ResolvedStreamingParams, should_stream_file_content,
};
use betterlite_core::api::request_body::JsonObject as RequestObject;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use http::request::Parts;
use tokio_util::task::TaskTracker;

use self::answer::{buffered, open_answered, refuse};
use super::catalog::CredentialSecret;
use super::ports::OpenCall;
use super::state::FileContentState;
use crate::api::provider_hints::{provider_from_body, provider_from_headers, provider_from_query};
use crate::api::vector_file_resolution::Caller;

mod answer;
mod intake;
mod routing;
mod stream;
pub(super) mod support;

pub(super) struct ContentRequest<'request> {
    pub(super) file_id: &'request str,
    pub(super) path_provider: Option<&'request str>,
    pub(super) parts: &'request Parts,
    pub(super) body: &'request RequestObject,
    // the auth stage's configured recursion limit, which the routed model's grant is checked against
    pub(super) max_recurse_depth: i64,
    // the server's tracker, which owns a dropped stream's cleanup until shutdown awaits it
    pub(super) tasks: TaskTracker,
}

pub(super) struct Chosen<'chosen> {
    pub(super) provider: &'chosen str,
    pub(super) outcome: &'chosen RoutingOutcome,
}

// a step that gave up: the data its failure hook sees, boxed under result_large_err's limit, and the envelope it renders
struct Refusal {
    data: Box<JsonObject>,
    envelope: ErrorEnvelope,
}

pub(super) async fn run<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    request: ContentRequest<'_>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + CredentialSecret + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let mut payload = match intake::prepare(state, caller, &request).await {
        Ok(data) => data,
        Err(Refusal { data, envelope }) => {
            return refuse(state.hooks.as_ref(), caller, &data, envelope).await;
        }
    };
    let provider = match provider_hint(request.path_provider, request.parts, request.body) {
        Ok(provider) => provider,
        Err(envelope) => {
            return refuse(state.hooks.as_ref(), caller, &payload, envelope).await;
        }
    };
    if let Some(failure) = intake::lifecycle(request.file_id) {
        return refuse(state.hooks.as_ref(), caller, &payload, failure.envelope()).await;
    }
    match route(state, caller, &mut payload, &request, &provider).await {
        Ok(response) => response,
        Err(Refusal { data, envelope }) => {
            refuse(state.hooks.as_ref(), caller, &data, envelope).await
        }
    }
}

async fn route<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    request: &ContentRequest<'_>,
    provider: &str,
) -> Result<Response, Refusal>
where
    Catalog: CredentialCatalog<Error = ProxyException> + CredentialSecret + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let outcome = routing::grant(state, caller, data, request).await?;
    let team_credentials = if outcome.use_model_routing {
        None
    } else {
        routing::apply_team(state, caller, data, provider)?
    };
    let chosen = Chosen {
        provider,
        outcome: &outcome,
    };
    let resolved = routing::stream_params(
        state.catalog.as_deref(),
        data,
        request,
        &chosen,
        team_credentials.clone(),
    )?;
    if should_stream_file_content(Some(resolved.provider.as_str())) {
        Ok(streamed(state, caller, resolved, &outcome, &request.tasks).await)
    } else {
        Ok(buffered(state, caller, data, request, &chosen, team_credentials).await)
    }
}

// the streaming helper's provider decides the call, and ?stream never does
async fn streamed<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    resolved: ResolvedStreamingParams,
    outcome: &RoutingOutcome,
    tasks: &TaskTracker,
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
    open_answered(state, caller, call, failure_data, tasks).await
}

fn provider_hint(
    path_provider: Option<&str>,
    parts: &Parts,
    body: &RequestObject,
) -> Result<String, ErrorEnvelope> {
    let header = provider_from_headers(&parts.headers);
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
        .map_err(|error| ErrorEnvelope::new(400, error.to_string()))
}
