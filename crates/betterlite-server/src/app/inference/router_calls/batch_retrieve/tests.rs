#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use super::batch_retrieve;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const CONFIG: &str = "model_list:
  - model_name: reports
    model_info: {id: first}
    litellm_params: {model: openai/gpt-4o, api_key: key-one}
  - model_name: reports
    model_info: {id: second}
    litellm_params: {model: openai/gpt-4o-mini, api_key: key-two}
router_settings:
  routing_strategy: simple-shuffle
";

fn installed() -> Arc<ServerState> {
    let variables = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(CONFIG)
    .unwrap();
    let executor = chat_executor(&config, &variables, StdRng::seed_from_u64(42)).unwrap();
    let resources = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        variables,
    )
    .unwrap();
    assert!(
        resources
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(resources),
    ))
}

#[derive(Default)]
struct ReadBatch(Mutex<Vec<Json>>);

#[async_trait]
impl GenericCallExecutor for ReadBatch {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert_eq!(request.call_type, "aretrieve_batch");
        let args = request.args;
        assert_eq!(args["batch_id"], Json::Text(String::from("job")));
        assert_eq!(
            args["custom_llm_provider"],
            Json::Text(String::from("openai"))
        );
        assert!(!args.contains_key("original_function"));
        let Json::Object(metadata) = &args["litellm_metadata"] else {
            panic!("missing batch metadata");
        };
        assert_eq!(metadata["model_group"], Json::Text(String::from("reports")));
        assert_eq!(metadata["deployment"], args["model"]);
        assert_eq!(metadata["model_info"], args["model_info"]);
        self.0.lock().unwrap().push(args["api_key"].clone());
        if args["model"] == Json::Text(String::from("openai/gpt-4o")) {
            return Err(GenericError::from(plain_error("unknown batch")));
        }
        Ok(GenericOutcome::Json(
            serde_json::from_str(r#"{"id":"job","status":"completed"}"#).unwrap(),
        ))
    }
}

#[rstest]
#[case::group(Some("reports"))]
#[case::all(None)]
#[tokio::test]
async fn reads_from_second_deployment(#[case] model: Option<&str>) {
    let state = installed();
    let read = Arc::new(ReadBatch::default());
    let router = batch_retrieve(&state, Arc::<ReadBatch>::clone(&read)).unwrap();
    let request: RequestMap =
        serde_json::from_str(r#"{"batch_id":"job","custom_llm_provider":"caller"}"#).unwrap();
    let batch = router.aretrieve_batch(model, request).await.unwrap();
    let expected: Json = serde_json::from_str(r#"{"id":"job","status":"completed"}"#).unwrap();
    assert_eq!(batch, expected);
    assert_eq!(
        *read.0.lock().unwrap(),
        [
            Json::Text(String::from("key-one")),
            Json::Text(String::from("key-two"))
        ]
    );
}
