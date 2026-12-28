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

use super::super::catalog::ContentGrants;
use super::super::reply::exception_envelope;
use super::super::state::FileContentState;
use super::support::{NoProviders, model_hints, routing_envelope};
use super::{Chosen, ContentRequest, Refusal};
use crate::api::vector_file_resolution::Caller;
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::route_match::file_paths;
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;

pub(super) async fn grant<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    catalog: Option<&Catalog>,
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
    let mut rule = request
        .parts
        .extensions
        .get::<Arc<EntityModelRule>>()
        .cloned();
    if rule.is_none()
        && let Some(server) = request.parts.extensions.get::<Arc<ServerState>>()
    {
        let built = production_rule(server, caller.auth, &request.tasks, catalog);
        rule = Some(built.map_err(|error| Refusal {
            data: Box::new(data.clone()),
            envelope: ErrorEnvelope::new(500, error.to_string()),
        })?);
    }
    let grants = rule.as_deref().map_or_else(
        || ContentGrants::Shared(state.grants.as_ref()),
        |entity| ContentGrants::Entity {
            rule: entity,
            max_recurse_depth: request.max_recurse_depth,
        },
    );
    handle_model_based_routing(catalog, &grants, &routing, caller.principal)
        .await
        .map_err(|error| Refusal {
            data: Box::new(data.clone()),
            envelope: routing_envelope(&error),
        })
}

// get_credentials_for_model fills the provider's credentials in place; a failure is the handler's 500
pub(super) fn apply_team<Catalog>(
    catalog: Option<&Catalog>,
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
    apply_team_trusted(data, catalog, caller.principal, provider, &expansion).map_err(|error| {
        Refusal {
            data: Box::new(data.clone()),
            envelope: ErrorEnvelope::new(500, error.to_string()),
        }
    })
}

pub(super) fn stream_params<Catalog>(
    data: &JsonObject,
    request: &ContentRequest<'_>,
    chosen: &Chosen<'_, Catalog>,
) -> Result<ResolvedStreamingParams, Refusal>
where
    Catalog: CredentialCatalog,
{
    let call = StreamingParamsCall {
        custom_llm_provider: chosen.provider,
        file_id: request.file_id,
        data,
        should_route: chosen.outcome.use_model_routing,
        original_file_id: chosen.outcome.original_file_id.as_deref(),
        credentials: chosen.outcome.credentials.as_ref(),
    };
    let mut resolved = resolve_streaming_params(&call).map_err(|error| Refusal {
        data: Box::new(data.clone()),
        envelope: ErrorEnvelope::new(500, error.to_string()),
    })?;
    let model_provider = chosen
        .outcome
        .use_model_routing
        .then_some(resolved.provider.as_str());
    file_paths::validate(request.path_provider, model_provider).map_err(|error| Refusal {
        data: Box::new(data.clone()),
        envelope: exception_envelope(&error),
    })?;
    let secret = chosen
        .outcome
        .model
        .as_deref()
        .and_then(|model| chosen.catalog?.provider_secret(model, None));
    if let Some(key) = secret {
        let snapshot = resolved.trusted_credentials.get_or_insert_default();
        snapshot.values.insert(String::from("api_key"), key);
    }
    if resolved.trusted_credentials.is_none() {
        resolved
            .trusted_credentials
            .clone_from(&chosen.team_credentials);
    }
    Ok(resolved)
}
