use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::ExposeSecret as _;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

pub(crate) fn loaded_state(config: &Config, variables: &BTreeMap<String, String>) -> ServerState {
    let state = with_executor(config, config, variables);
    assert!(state.token_limits.is_some(), "the routing runtime builds");
    state
}

pub(super) fn with_executor(
    config: &Config,
    executor_config: &Config,
    variables: &BTreeMap<String, String>,
) -> ServerState {
    let executor = chat_executor(executor_config, variables, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        variables.clone(),
    )
    .unwrap();
    ServerState::new(config, Arc::new(executor), Arc::new(memory))
}

pub(crate) fn load_before_exports(yaml: &str) -> (Config, BTreeMap<String, String>) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("ROW_KEY".to_owned(), "original".to_owned())]),
    }
    .load(yaml)
    .unwrap();
    let value = config.environment_variables["ROW_KEY"].as_ref().unwrap();
    let exported = BTreeMap::from([("ROW_KEY".to_owned(), value.expose_secret().to_owned())]);
    (config, exported)
}

// router_boot supplies the id from the original environment, while the executor sees the exported variables.
pub(crate) fn tls_state(address: SocketAddr) -> (Arc<ServerState>, String) {
    let yaml = format!(
        "environment_variables: {{ROW_KEY: exported}}\nmodel_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, ssl_verify: false, api_base: 'https://{address}/v1', api_key: os.environ/ROW_KEY, drop_params: true}}\n"
    );
    let (config, exported) = load_before_exports(&yaml);
    let state = Arc::new(loaded_state(&config, &exported));
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let entry = &mut parts.entries[0];
    entry
        .litellm_params
        .insert("drop_params".to_owned(), Json::Bool(true));
    let id = generate_model_id(&entry.model_name, &entry.litellm_params);
    assert_eq!(parts.generated_ids, [Some(id.clone())]);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    (state, id)
}
