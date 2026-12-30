use std::sync::{Arc, Mutex};

use betterlite_config::credentials::CredentialItem;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use super::{
    FakeEmbeddings, assemble, completion_parts, json_request, proxy_seam, sdk_call, state_from,
};
use crate::state::ServerState;

const CONFIG: &str = "model_list:\n  - model_name: jobs\n    model_info:\n      id: jobs-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      litellm_credential_name: shared\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n";
const STORED: &str = r#"{"credential_name":"shared","credential_info":{},"credential_values":{"api_key":"sk-stored"}}"#;

fn jobs_state() -> Arc<ServerState> {
    let state = state_from(CONFIG);
    // Startup installs the full deployment row. The typed projection alone omits the credential name.
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let name = state.config.sections.model_info_v1.deployments[0]
        .litellm_credential_name
        .clone()
        .unwrap();
    parts.entries[0]
        .litellm_params
        .insert(String::from("litellm_credential_name"), Json::Text(name));
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

#[tokio::test]
async fn batch_cancel_reads_the_credential_stored_after_assembly() {
    let state = jobs_state();
    let executor = Arc::new(FakeEmbeddings {
        failure: None,
        seen: Mutex::new(Vec::new()),
    });
    let shared_executor = Arc::clone(&executor);
    let registered: Arc<dyn GenericCallExecutor> = shared_executor;
    let calls = assemble(
        &state,
        &proxy_seam(&state).unwrap(),
        completion_parts(&state).unwrap(),
        vec![(String::from("acancel_batch"), registered)],
        sdk_call(&state),
    )
    .unwrap();
    let stored: CredentialItem = serde_json::from_str(STORED).unwrap();
    state.shared.credentials.upsert_credentials(vec![stored]);
    let request = json_request(r#"{"batch_id":"batch-1"}"#);
    calls
        .batch
        .batch_call(BatchCall::Cancel, "jobs", request)
        .await
        .unwrap();
    let seen = executor.seen.lock().unwrap().clone();
    let [args] = seen.as_slice() else {
        panic!("the cancel reached the provider {} times", seen.len());
    };
    let stored_key = Json::Text(String::from("sk-stored"));
    assert_eq!(args.get("api_key"), Some(&stored_key));
    let batch_id = Json::Text(String::from("batch-1"));
    assert_eq!(args.get("batch_id"), Some(&batch_id));
    assert!(!args.contains_key("litellm_credential_name"));
}
