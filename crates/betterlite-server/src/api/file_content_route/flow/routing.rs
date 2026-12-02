use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_core::api::file_content_route::ErrorEnvelope;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingOutcome, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_stream_logging::handler::{
    ResolvedStreamingParams, StreamingParamsCall, resolve_streaming_params,
};
use betterlite_error::proxy_exception::{ProxyException, openai_error_type_for};
use betterlite_models::model_registration::JsonObject;

use super::super::state::{Caller, FileContentState};
use super::support::{NoProviders, model_hints, routing_envelope, team_expansion};
use super::{Chosen, ContentRequest, Refusal};

pub(super) async fn grant<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &JsonObject,
    request: &ContentRequest<'_>,
) -> Result<RoutingOutcome, Refusal>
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
        Err(error) => Err(Refusal {
            data: Box::new(data.clone()),
            envelope: routing_envelope(&error),
        }),
    }
}

// get_credentials_for_model fills the provider's credentials in place; a failure is the handler's 500
pub(super) fn apply_team<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    provider: &str,
) -> Result<(), Refusal>
where
    Catalog: CredentialCatalog<Error = ProxyException>,
{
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
        Err(error) => Err(Refusal {
            data: Box::new(data.clone()),
            envelope: ErrorEnvelope::new(
                500,
                error.to_string(),
                openai_error_type_for(500).to_owned(),
            ),
        }),
    }
}

pub(super) fn stream_params(
    data: &JsonObject,
    request: &ContentRequest<'_>,
    chosen: &Chosen<'_>,
) -> Result<ResolvedStreamingParams, Refusal> {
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
        Err(error) => Err(Refusal {
            data: Box::new(data.clone()),
            envelope: ErrorEnvelope::new(
                500,
                error.to_string(),
                openai_error_type_for(500).to_owned(),
            ),
        }),
    }
}
