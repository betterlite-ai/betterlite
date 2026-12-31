use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::auth_headers::mode::flags;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_vertex::credential_sources::sdk::SystemClock;

use super::caller_keys::CallerKeyAuth;
use super::loader::RequestLoader;
use crate::app::pass_through::ports::router::PassthroughLookup;
use crate::app::pass_through::ports::vector::access::VectorAccessAdapter;
use crate::app::pass_through::ports::vertex::{CredentialAdapter, KeyAuthAdapter};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::vertex_passthrough_routes::deps::{
    VertexAuthParts, VertexRelay, VertexResolution, VertexRouteDeps,
};

// B3623's routes over B8641's adapters; the key check drops the caller key headers once it has read the key
pub(super) fn vertex_deps(ps: &PassThroughState, relay: Arc<dyn VertexRelay>) -> VertexRouteDeps {
    let ports = &ps.ports;
    let config = &ps.config;
    let sections = &config.sections;
    VertexRouteDeps {
        key_auth: Arc::new(CallerKeyAuth {
            server: Arc::clone(&ps.routes.server),
            startup: sections.auth_headers.custom_key_header_name.clone(),
            auth: Arc::<KeyAuthAdapter>::clone(&ports.key_auth),
        }),
        store_access: Arc::<VectorAccessAdapter>::clone(&ports.vector_access),
        credentials: Arc::<CredentialAdapter>::clone(&ports.credentials),
        deployment_lookup: Some(Arc::<PassthroughLookup>::clone(&ports.deployment_lookup)),
        relay,
        resolution: resolution(ps),
        auth: VertexAuthParts {
            clock: Arc::new(SystemClock),
            executor: Arc::new(RequestLoader {
                server: Arc::clone(&ps.routes.server),
            }),
            tasks: ports.allowlists.tasks.clone(),
            master_key: config.general_settings.master_key.clone(),
            auth_mode: flags(&sections.auth_headers),
            custom_auth_configured: sections.custom_auth.callable.is_some(),
            litellm_key_header_name: sections.auth_headers.custom_key_header_name.clone(),
            endpoint_headers: Vec::new(),
        },
    }
}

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
