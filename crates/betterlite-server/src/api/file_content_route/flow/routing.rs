use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_core::api::file_content_route::ErrorEnvelope;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingOutcome, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_stream_logging::handler::{
    ResolvedStreamingParams, StreamingParamsCall, resolve_streaming_params,
};
use betterlite_core::api::model_credentials::apply_team_trusted;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;

use super::super::catalog::{ContentGrants, CredentialSecret};
use super::super::state::FileContentState;
use super::support::{NoProviders, model_hints, routing_envelope};
use super::{Chosen, ContentRequest, Refusal};
use crate::api::vector_file_resolution::Caller;
use crate::auth::entity_model_access::EntityModelRule;
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;

pub(super) async fn grant<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &JsonObject,
    request: &ContentRequest<'_>,
) -> Result<RoutingOutcome, Refusal>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync,
{
    let hints = model_hints(request.parts, request.body);
    let routing = RoutingRequest {
        file_id: request.file_id,
        hints: &hints,
        check_file_id_encoding: true,
    };
    let rule = request
        .parts
        .extensions
        .get::<Arc<EntityModelRule>>()
        .cloned()
        .or_else(|| {
            request
                .parts
                .extensions
                .get::<Arc<ServerState>>()
                .map(|server| production_rule(server, caller.auth, &request.tasks))
        });
    let grants = match rule.as_deref() {
        Some(entity) => ContentGrants::Entity {
            rule: entity,
            max_recurse_depth: request.max_recurse_depth,
        },
        None => ContentGrants::Shared(state.grants.as_ref()),
    };
    handle_model_based_routing(
        state.catalog.as_deref(),
        &grants,
        &routing,
        caller.principal,
    )
    .await
    .map_err(|error| Refusal {
        data: Box::new(data.clone()),
        envelope: routing_envelope(&error),
    })
}

// get_credentials_for_model fills the provider's credentials in place; a failure is the handler's 500
pub(super) fn apply_team<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    provider: &str,
) -> Result<Option<TrustedCredentials>, Refusal>
where
    Catalog: CredentialCatalog<Error = ProxyException>,
{
    let providers = NoProviders;
    let credentials = CredentialSnapshot::new(Vec::new());
    let expansion = ExpansionContext {
        providers: &providers,
        credentials: &credentials,
        deployments: None,
    };
    match apply_team_trusted(
        data,
        state.catalog.as_deref(),
        caller.principal,
        provider,
        &expansion,
    ) {
        Ok(trusted) => Ok(trusted),
        Err(error) => Err(Refusal {
            data: Box::new(data.clone()),
            envelope: ErrorEnvelope::new(500, error.to_string()),
        }),
    }
}

pub(super) fn stream_params<Catalog>(
    catalog: Option<&Catalog>,
    data: &JsonObject,
    request: &ContentRequest<'_>,
    chosen: &Chosen<'_>,
) -> Result<ResolvedStreamingParams, Refusal>
where
    Catalog: CredentialSecret,
{
    let call = StreamingParamsCall {
        custom_llm_provider: chosen.provider,
        file_id: request.file_id,
        data,
        should_route: chosen.outcome.use_model_routing,
        original_file_id: chosen.outcome.original_file_id.as_deref(),
        credentials: chosen.outcome.credentials.as_ref(),
    };
    match resolve_streaming_params(&call) {
        Ok(mut resolved) => {
            let secret = chosen
                .outcome
                .model
                .as_deref()
                .and_then(|model| catalog.and_then(|source| source.secret_for(model)));
            if let Some(key) = secret {
                let snapshot = resolved.trusted_credentials.get_or_insert_default();
                snapshot.values.insert(String::from("api_key"), key);
            }
            if resolved.trusted_credentials.is_none() {
                resolved.trusted_credentials = chosen.team_credentials.clone();
            }
            Ok(resolved)
        }
        Err(error) => Err(Refusal {
            data: Box::new(data.clone()),
            envelope: ErrorEnvelope::new(500, error.to_string()),
        }),
    }
}
