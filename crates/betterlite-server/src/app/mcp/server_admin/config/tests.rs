#![cfg(test)]

use std::path::PathBuf;
use std::sync::Arc;

use betterlite_server_mcp::mcp::server_admin::ports::{ConfigStore as _, StoredConfig};
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use serde_json::json;
use tokio::sync::Mutex;

use super::LiveConfigStore;
use crate::shared_ports::tests::support::Store;

fn public_list_config() -> StoredConfig {
    serde_json::from_value(json!({
        "litellm_settings": {"public_mcp_servers": ["test-srv-1"]},
        "environment_variables": {"TEST_API_KEY": "sk-test-secret"},
    }))
    .unwrap()
}

// store_model_in_db on and a database, so the save takes the database branch that alone can write environment variables
fn store_over(database: &Arc<Store>) -> LiveConfigStore {
    let shared: Arc<dyn ConfigStateDatabase> = Arc::<Store>::clone(database);
    let state = ProxyConfigState::new(PathBuf::from("unused-config.yaml"), true);
    LiveConfigStore {
        config: Arc::new(Mutex::new(state)),
        database: Some(shared),
    }
}

#[tokio::test]
async fn a_save_carries_no_environment_variables() {
    let database = Arc::new(Store::default());
    let store = store_over(&database);
    store.save_config(public_list_config()).await.unwrap();
    let names: Vec<String> = database
        .inserted_rows()
        .into_iter()
        .map(|(name, _value)| name)
        .collect();
    assert!(
        !names.iter().any(|name| name == "environment_variables"),
        "{names:?}"
    );
}

#[tokio::test]
async fn the_next_read_sees_the_saved_public_list() {
    let database = Arc::new(Store::default());
    let store = store_over(&database);
    store.save_config(public_list_config()).await.unwrap();
    let config = store.get_config().await.unwrap();
    assert_eq!(
        config["litellm_settings"]["public_mcp_servers"],
        json!(["test-srv-1"])
    );
}
