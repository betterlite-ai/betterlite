pub mod logging;
pub mod router;
pub mod tokens;
pub mod vector;
pub mod vertex;

mod tests;

use std::sync::{Arc, RwLock};

use betterlite_bedrock::count_call::factory::BedrockModelInfo;
use betterlite_bedrock::count_call::handler::BedrockCountTokensHandler;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_http::proxy::ProxiedClient;
use betterlite_server_ops::milvus_vector_config::MilvusProviderPorts;
use tokio_util::task::TaskTracker;

use self::logging::HooksAdapter;
use self::router::AllowlistAdapter;
use self::tokens::CountTokensAdapter;
use self::vector::{VectorAccessAdapter, VectorProviderAdapter, VectorRegistryAdapter};
use self::vertex::{CredentialAdapter, KeyAuthAdapter, RelayAdapter};
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::ServerState;

// B641's handler over the server's client and AWS chain, as the utility token counter builds it
pub type BedrockCountTokens =
    CountTokensAdapter<BedrockCountTokensHandler<ProxiedClient, AwsCredentialChain>>;

// The values Shared does not hold: the one credential router, the one handler factory, the settings store and the tracker the grant reads spawn on
pub struct PortInputs {
    pub credentials: Arc<RwLock<PassthroughEndpointRouter>>,
    pub routes: Arc<dyn PassThroughRoutes>,
    pub settings: ProxySettingsStore,
    pub tasks: TaskTracker,
}

// Build it at mount and keep it out of ServerState: the auth adapters hold the state, so storing them there is an Arc cycle
pub struct PassThroughPorts {
    pub hooks: Arc<HooksAdapter>,
    pub allowlists: Arc<AllowlistAdapter>,
    pub vector_registry: Arc<VectorRegistryAdapter>,
    pub vector_access: Arc<VectorAccessAdapter>,
    pub vector_providers: Arc<VectorProviderAdapter>,
    pub key_auth: Arc<KeyAuthAdapter>,
    pub credentials: Arc<CredentialAdapter>,
    pub relay: Arc<RelayAdapter>,
    pub count_tokens: Arc<BedrockCountTokens>,
    pub settings: Arc<ProxySettingsStore>,
}

impl PassThroughPorts {
    #[must_use]
    pub fn new(state: &Arc<ServerState>, inputs: PortInputs) -> Self {
        let shared = &state.shared;
        let counter = BedrockModelInfo::default()
            .get_token_counter(shared.client.clone(), shared.aws_credentials.clone());
        let milvus = MilvusProviderPorts {
            secrets: Arc::clone(&shared.secrets),
            environment: shared.environment.clone(),
        };
        Self {
            hooks: Arc::new(HooksAdapter {
                logging: Arc::clone(&shared.proxy_logging),
            }),
            allowlists: Arc::new(AllowlistAdapter {
                state: Arc::clone(state),
                tasks: inputs.tasks,
            }),
            vector_registry: Arc::new(VectorRegistryAdapter),
            vector_access: Arc::new(VectorAccessAdapter),
            vector_providers: Arc::new(VectorProviderAdapter { milvus }),
            key_auth: Arc::new(KeyAuthAdapter {
                state: Arc::clone(state),
            }),
            credentials: Arc::new(CredentialAdapter {
                router: inputs.credentials,
            }),
            relay: Arc::new(RelayAdapter {
                routes: inputs.routes,
            }),
            count_tokens: Arc::new(CountTokensAdapter {
                handler: counter.handler,
            }),
            settings: Arc::new(inputs.settings),
        }
    }
}
