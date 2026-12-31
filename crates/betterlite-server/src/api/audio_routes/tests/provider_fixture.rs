use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::ExposeSecret as _;

use super::support::{BodyPreparation, NoHooks};
use crate::api::audio_routes::AudioState;
use crate::api::audio_routes::calls::AudioCalls;
use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::production::support::AudioContext;
use crate::app::inference::router_completion::tests::install_router;
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::vertex_embedding::tests::test_vertex_mint;
use crate::server::shared_state::tests::shared_for;
use crate::state::ServerState;

struct BoundProvider(ServerState);

impl AudioContext for BoundProvider {
    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>) {
        (&self.0.executor, Some(&self.0))
    }

    fn bound(&self, model: &str) -> Option<(usize, &ChatDeployment)> {
        self.0
            .executor
            .deployments
            .iter()
            .enumerate()
            .find(|(_, row)| row.model_group == model)
    }
}

pub(super) fn configured_executor(config: &Config) -> (ChatExecutor, BTreeMap<String, String>) {
    let environment = config
        .environment_variables
        .iter()
        .filter_map(|(name, value)| {
            Some((name.clone(), value.as_ref()?.expose_secret().to_owned()))
        })
        .collect();
    let executor = chat_executor(config, &environment, StdRng::seed_from_u64(1)).unwrap();
    (executor, environment)
}

pub(super) fn routed_state(config: Config, cached: Option<ProxiedClient>) -> AudioState {
    let server = configured_server(&config, cached);
    fixture(config, server, true)
}

pub(super) fn configured_server(config: &Config, cached: Option<ProxiedClient>) -> ServerState {
    let (executor, environment) = configured_executor(config);
    let mut shared = shared_for(
        config,
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        environment,
        None,
    )
    .unwrap();
    if let Some(client) = cached {
        let [first, second] = executor.deployments.as_slice() else {
            panic!("expected duplicate deployments");
        };
        assert_eq!(first.model_id, second.model_id);
        shared.client.deployments = Arc::new(BTreeMap::from([(first.model_id.clone(), client)]));
    }
    ServerState::new(config, Arc::new(executor), Arc::new(shared))
}

pub(super) fn fixture(config: Config, server: ServerState, routed: bool) -> AudioState {
    let calls: Arc<dyn AudioCalls> = if routed {
        let executor = Arc::new(server);
        assert!(install_router(&executor, false));
        Arc::new(ProductionCalls {
            executor,
            vertex_mint: test_vertex_mint(),
            cache: Arc::default(),
        })
    } else {
        Arc::new(ProductionCalls {
            executor: Arc::new(BoundProvider(server)),
            vertex_mint: test_vertex_mint(),
            cache: Arc::default(),
        })
    };
    AudioState {
        config: Arc::new(config),
        user_model: None,
        calls,
        preparation: Arc::new(BodyPreparation),
        hooks: Arc::new(NoHooks),
        upload_closes: Arc::default(),
    }
}
