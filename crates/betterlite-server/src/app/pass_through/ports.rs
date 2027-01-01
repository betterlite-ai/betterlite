pub mod live;
pub mod logging;
pub mod router;
pub mod tokens;
pub mod vector;
pub mod vertex;

mod tests;

use std::sync::Arc;

use betterlite_bedrock::count_call::factory::BedrockModelInfo;
use betterlite_bedrock::count_call::handler::BedrockCountTokensHandler;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables;
use betterlite_http::proxy::ProxiedClient;
use betterlite_server_ops::milvus_vector_config::MilvusProviderPorts;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use tokio_util::task::TaskTracker;

use self::live::{LivePorts, live_ports};
use self::logging::HooksAdapter;
use self::router::{AllowlistAdapter, PassthroughLookup};
use self::tokens::CountTokensAdapter;
use self::vector::access::VectorAccessAdapter;
use self::vector::{VectorProviderAdapter, VectorRegistryAdapter};
use self::vertex::{CredentialAdapter, KeyAuthAdapter, RelayAdapter};
use crate::api::vector_search_routes::registry::Stores;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

// B641's handler over the server's client and AWS chain, as the utility token counter builds it
pub type BedrockCountTokens =
    CountTokensAdapter<BedrockCountTokensHandler<ProxiedClient, AwsCredentialChain>>;

// the Bedrock model info both count routes build: the shared live secrets and boto3's profile region
pub(crate) fn bedrock_model_info(state: &ServerState) -> BedrockModelInfo {
    BedrockModelInfo {
        session_region: state
            .config
            .sections
            .bedrock_aws_endpoints
            .session_region
            .clone(),
        secrets: state.shared.live_secrets.clone(),
    }
}

// The route factory and its collaborators are supplied at mount, after Shared is built.
pub struct PortInputs {
    pub routes: Arc<dyn PassThroughRoutes>,
    pub tasks: TaskTracker,
    pub tables: Arc<dyn VectorEndpointTables>,
}

// Build it at mount and keep it out of ServerState: the auth adapters hold the state, so storing them there is an Arc cycle
pub struct PassThroughPorts {
    pub hooks: Arc<HooksAdapter>,
    pub deployment_lookup: Arc<PassthroughLookup>,
    pub allowlists: Arc<AllowlistAdapter>,
    pub vector_registry: Arc<VectorRegistryAdapter>,
    pub vector_access: Arc<VectorAccessAdapter>,
    pub vector_providers: Arc<VectorProviderAdapter>,
    pub key_auth: Arc<KeyAuthAdapter>,
    pub credentials: Arc<CredentialAdapter>,
    pub relay: Arc<RelayAdapter>,
    pub count_tokens: Arc<BedrockCountTokens>,
    pub settings: Arc<ProxySettingsStore>,
    pub live: LivePorts,
}

impl PassThroughPorts {
    #[must_use]
    pub fn new(state: &Arc<ServerState>, inputs: PortInputs) -> Self {
        let shared = &state.shared;
        let counter = bedrock_model_info(state)
            .get_token_counter(shared.client.clone(), shared.aws_credentials.clone());
        let milvus = MilvusProviderPorts {
            secrets: Arc::clone(&shared.secrets),
            environment: shared.environment.clone(),
        };
        let logging = Arc::clone(&shared.proxy_logging);
        let router = Arc::clone(&shared.config_sync.pass_through.credentials);
        let handler = counter.handler;
        let factory = inputs.routes;
        Self {
            hooks: Arc::new(HooksAdapter { logging }),
            deployment_lookup: Arc::new(PassthroughLookup {
                state: Arc::clone(state),
                random: || StdRng::try_from_rng(&mut SysRng),
            }),
            live: live_ports(state, inputs.tasks.clone()),
            allowlists: Arc::new(AllowlistAdapter {
                state: Arc::clone(state),
                tasks: inputs.tasks,
            }),
            vector_registry: Arc::new(VectorRegistryAdapter {
                vector_stores: Arc::clone(&shared.vector_stores),
            }),
            vector_access: Arc::new(VectorAccessAdapter {
                vector_stores: Arc::clone(&shared.vector_stores),
                stores: Stores::new(state, routed_stores(state)),
                tables: inputs.tables,
            }),
            vector_providers: Arc::new(VectorProviderAdapter { milvus }),
            key_auth: Arc::new(KeyAuthAdapter {
                state: Arc::clone(state),
            }),
            credentials: Arc::new(CredentialAdapter { router }),
            relay: Arc::new(RelayAdapter { routes: factory }),
            count_tokens: Arc::new(CountTokensAdapter { handler }),
            settings: Arc::clone(&shared.general_settings),
        }
    }
}
