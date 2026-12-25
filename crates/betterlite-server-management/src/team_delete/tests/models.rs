#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use betterlite_db::database_replica::stores::RoutedStores;

use super::database;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_team_assignment::types::ModelEviction;
use crate::team_delete::models::PostgresModelDeletion;
use crate::team_delete::ports::TeamModelDeletion as _;

struct Recorder(Mutex<Vec<String>>);

impl ModelEviction for Recorder {
    fn remove_catalog_entries(&self, model_ids: &BTreeSet<String>) {
        let seen = format!("catalog:{model_ids:?}");
        self.0.lock().unwrap().push(seen);
    }

    fn delete_deployment(&self, model_id: &str) {
        self.0.lock().unwrap().push(format!("router:{model_id}"));
    }
}

const MODEL_SEED: &str = r#"INSERT INTO "LiteLLM_ProxyModelTable" (model_id, model_name, litellm_params, model_info, created_by, updated_by) VALUES ('m-a', 'model_name_team-a_gpt', '{}', '{"team_id":"team-a"}', 'seed', 'seed'), ('m-b', 'model_name_team-b_gpt', '{}', '{"team_id":"team-b"}', 'seed', 'seed');"#;

#[tokio::test]
async fn postgres_model_deletion_evicts_through_the_port() {
    let db = database(MODEL_SEED).await;
    let eviction = Recorder(Mutex::new(Vec::new()));
    let stores = RoutedStores::writer_only(Arc::new(db.store.clone()));
    let models = PostgresModelDeletion {
        stores: &stores,
        cache: None,
        lock: &ModelReconcileLock::default(),
        eviction: &eviction,
    };
    models
        .delete_team_models(&[String::from("team-a")])
        .await
        .unwrap();
    assert_eq!(
        *eviction.0.lock().unwrap(),
        ["catalog:{\"m-a\"}", "router:m-a"]
    );
    db.close().await;
}
