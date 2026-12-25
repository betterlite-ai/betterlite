use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};

use crate::routes::tests::state_for;
use crate::state::ServerState;

pub(super) const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
pub(super) const SSE_HEADERS: [(&str, &str); 1] = [("content-type", "text/event-stream")];

// a server over the config, with no router installed yet
pub(super) fn configured(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

pub(super) fn installed(source: &str) -> Arc<ServerState> {
    let state = configured(source);
    let construction = RouterConstruction::default();
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
    state
}

pub(super) fn upstream(status: &str, headers: &[(&str, &str)], body: &str) -> Serving {
    serve(reply(status, headers, body), Duration::ZERO).unwrap()
}

// two hosted vLLM groups, each deployment at its own mock upstream
pub(super) fn two_deployments(primary: SocketAddr, backup: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: primary\n    model_info:\n      id: primary-one\n    litellm_params:\n      model: hosted_vllm/primary-model\n      api_base: http://{primary}/v1\n      api_key: deployment-key\n  - model_name: backup\n    model_info:\n      id: backup-one\n    litellm_params:\n      model: hosted_vllm/backup-model\n      api_base: http://{backup}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}
