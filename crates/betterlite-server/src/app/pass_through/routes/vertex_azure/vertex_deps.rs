use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::auth_headers::mode::flags;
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
use crate::server::chat_setup::vertex_embedding::executor::VertexCredentialExecutor;
use crate::vertex_passthrough_auth::router_model::VertexDeploymentLookup;
use crate::vertex_passthrough_routes::deps::{VertexAuthParts, VertexResolution, VertexRouteDeps};

// get_llm_provider's inputs for the aiplatform route, read from the startup config like the rest of ps
fn resolution(ps: &PassThroughState) -> VertexResolution {
    let custom_handlers = &ps.config.sections.proxy_custom_dispatch.custom_provider_map;
    VertexResolution {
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
    }
}

// B3623's routes over B8641's adapters; the auth clock and executor are the ones the Live route's token state loads through
pub(super) fn vertex_deps(ps: &PassThroughState) -> VertexRouteDeps {
    let ports = &ps.ports;
    let sections = &ps.config.sections;
    let lookup: Arc<dyn VertexDeploymentLookup> =
        Arc::<PassthroughLookup>::clone(&ports.deployment_lookup);
    VertexRouteDeps {
        key_auth: Arc::<KeyAuthAdapter>::clone(&ports.key_auth),
        store_access: Arc::<VectorAccessAdapter>::clone(&ports.vector_access),
        credentials: Arc::<CredentialAdapter>::clone(&ports.credentials),
        deployment_lookup: Some(lookup),
        relay: Arc::<RelayAdapter>::clone(&ports.relay),
        resolution: resolution(ps),
        auth: VertexAuthParts {
            clock: Arc::clone(&ports.live.clock),
            executor: Arc::<VertexCredentialExecutor>::clone(&ports.live.executor),
            tasks: ports.allowlists.tasks.clone(),
            master_key: ps.config.general_settings.master_key.clone(),
            auth_mode: flags(&sections.auth_headers),
            custom_auth_configured: sections.custom_auth.callable.is_some(),
            litellm_key_header_name: sections.auth_headers.custom_key_header_name.clone(),
            endpoint_headers: endpoint_headers(&sections.auth_headers),
        },
    }
}

// the headers map of each general_settings.pass_through_endpoints entry, where the caller key names live
fn endpoint_headers(settings: &AuthHeaderSettings) -> Vec<JsonObject> {
    settings
        .pass_through_endpoints
        .iter()
        .flatten()
        .filter_map(|endpoint| endpoint.headers.as_ref())
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
                .collect()
        })
        .collect()
}
