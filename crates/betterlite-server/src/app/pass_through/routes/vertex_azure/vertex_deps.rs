use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Router;
use betterlite_auth::auth_headers::mode::flags;
use betterlite_auth::passthrough::caller_headers::header_sets::MAPPED_ROUTE_CALLER_KEY_HEADER;
use betterlite_config::sections::auth_headers::Settings as AuthHeaderSettings;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;

use crate::app::pass_through::ports::router::PassthroughLookup;
use crate::app::pass_through::ports::vector::access::VectorAccessAdapter;
use crate::app::pass_through::ports::vertex::{CredentialAdapter, KeyAuthAdapter, RelayAdapter};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::server::chat_setup::vertex_embedding::credential_parts;
use crate::vertex_passthrough_auth::router_model::VertexDeploymentLookup;
use crate::vertex_passthrough_routes::deps::{VertexAuthParts, VertexResolution, VertexRouteDeps};
use crate::vertex_passthrough_routes::vertex_routes_router;

// B3623's discovery, aiplatform and hyphen-alias routes over B8641's adapters
pub(super) fn vertex_router(ps: &PassThroughState) -> Router {
    let ports = &ps.ports;
    let lookup: Arc<dyn VertexDeploymentLookup> =
        Arc::<PassthroughLookup>::clone(&ports.deployment_lookup);
    let custom_handlers = &ps.config.sections.proxy_custom_dispatch.custom_provider_map;
    let resolution = VertexResolution {
        model_cost: Arc::clone(&ps.model_cost),
        known_model_names: BTreeSet::new(),
        custom_providers: custom_handlers
            .iter()
            .map(|item| item.provider.clone())
            .collect(),
        environment: ps.environment.as_ref().clone(),
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::from(ps.config.as_ref()),
    };
    vertex_routes_router(VertexRouteDeps {
        key_auth: Arc::<KeyAuthAdapter>::clone(&ports.key_auth),
        store_access: Arc::<VectorAccessAdapter>::clone(&ports.vector_access),
        credentials: Arc::<CredentialAdapter>::clone(&ports.credentials),
        deployment_lookup: Some(lookup),
        relay: Arc::<RelayAdapter>::clone(&ports.relay),
        resolution,
        auth: auth_parts(ps),
    })
}

// _prepare_vertex_auth_headers' collaborators, read from the startup config like the rest of ps
fn auth_parts(ps: &PassThroughState) -> VertexAuthParts {
    let sections = &ps.config.sections;
    // the Bedrock counter holds the server's one proxied client and AWS chain, and ps exposes them nowhere else
    let counter = &ps.ports.count_tokens.handler;
    let (clock, executor) = credential_parts(&ps.config, &counter.transport, &counter.credentials);
    VertexAuthParts {
        clock,
        executor,
        tasks: ps.ports.allowlists.tasks.clone(),
        master_key: ps.config.general_settings.master_key.clone(),
        auth_mode: flags(&sections.auth_headers),
        custom_auth_configured: sections.custom_auth.callable.is_some(),
        litellm_key_header_name: sections.auth_headers.custom_key_header_name.clone(),
        endpoint_headers: endpoint_headers(&sections.auth_headers),
    }
}

// operator_caller_key_names reads only the caller key mapping, so the endpoint's literal header values stay behind
pub(super) fn endpoint_headers(settings: &AuthHeaderSettings) -> Vec<JsonObject> {
    settings
        .pass_through_endpoints
        .iter()
        .flatten()
        .filter_map(|endpoint| {
            endpoint
                .headers
                .as_ref()?
                .get(MAPPED_ROUTE_CALLER_KEY_HEADER)
        })
        .map(|name| {
            JsonObject::from([(
                MAPPED_ROUTE_CALLER_KEY_HEADER.to_owned(),
                Json::Text(name.clone()),
            )])
        })
        .collect()
}
