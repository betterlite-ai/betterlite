#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::CallCounts;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use super::batch_create;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const CONFIG: &str = "
model_list:
  - model_name: jobs
    model_info:
      id: first
    litellm_params:
      model: openai/gpt-4o
      api_base: https://first.example/v1
      api_key: deployment-key
  - model_name: backup
    model_info:
      id: second
    litellm_params:
      model: openai/gpt-4o-mini
      api_base: https://second.example/v1
      api_key: deployment-key
router_settings:
  routing_strategy: simple-shuffle
  num_retries: 0
  fallbacks: [{jobs: [backup]}]
";

fn installed() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    let env = BTreeMap::new();
    let chat = chat_executor(&config, &env, StdRng::seed_from_u64(42)).unwrap();
    let memory = shared(Arc::clone(&chat.bundled_catalog), chat.client.clone(), env).unwrap();
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(memory)));
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<GenericRequest>>,
    error: Mutex<Option<ErrorClass>>,
}

#[async_trait]
impl GenericCallExecutor for Recorder {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        let pending = self
            .error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(error) = pending {
            return Err(GenericError::from(error));
        }
        let batch = RequestMap::from([(String::from("id"), Json::Text(String::from("batch-1")))]);
        Ok(GenericOutcome::Json(Json::Object(batch)))
    }
}

fn rejected() -> ErrorClass {
    ErrorClass::BadGateway(Box::new(ErrorContext {
        message: String::from("batch unavailable"),
        model: Some(String::from("openai/gpt-4o")),
        provider: Some(String::from("openai")),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

fn assert_deployment(call: &GenericRequest, model: &str, id: &str) {
    assert_eq!(call.call_type, "acreate_batch");
    assert_eq!(call.args.get("model"), Some(&Json::Text(model.to_owned())));
    assert_eq!(
        call.args.get("api_base"),
        Some(&Json::Text(format!("https://{id}.example/v1")))
    );
    assert_eq!(
        call.args.get("custom_llm_provider"),
        Some(&Json::Text(String::from("openai")))
    );
    assert_eq!(call.args.get("caching"), Some(&Json::Bool(false)));
    let Some(Json::Object(metadata)) = call.args.get("litellm_metadata") else {
        panic!("missing router metadata");
    };
    let Some(Json::Object(info)) = metadata.get("model_info") else {
        panic!("missing deployment information");
    };
    assert_eq!(info.get("id"), Some(&Json::Text(id.to_owned())));
}

#[tokio::test]
async fn built_from_shared_router() {
    let state = installed();
    let recorder = Arc::new(Recorder::default());
    let executor = Arc::clone(&recorder);
    let router = batch_create(&state, executor).unwrap();
    let input = serde_json::from_str(r#"{"input_file_id":"file-1"}"#).unwrap();
    let result = router.acreate_batch("jobs", input).await.unwrap();
    let GenericOutcome::Json(Json::Object(batch)) = result else {
        panic!("expected batch");
    };
    assert_eq!(batch.get("id"), Some(&Json::Text(String::from("batch-1"))));
    let calls = recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_deployment(&calls[0], "openai/gpt-4o", "first");
    assert_eq!(
        calls[0].args.get("input_file_id"),
        Some(&Json::Text(String::from("file-1")))
    );
    let shared_router = &state.shared.router_completion.get().unwrap().completion;
    let counts = shared_router.counters.lock().unwrap();
    assert_eq!(
        counts.get("openai/gpt-4o"),
        Some(&CallCounts {
            total: 1,
            success: 1,
            fail: 0
        })
    );
}

#[rstest]
#[case::disabled(r#"{"disable_fallbacks":true}"#)]
#[case::file_scoped(r#"{"input_file_id":"file-1"}"#)]
#[tokio::test]
async fn executor_error_reaches_caller(#[case] request: &str) {
    let state = installed();
    let recorder = Arc::new(Recorder::default());
    *recorder.error.lock().unwrap() = Some(rejected());
    let executor = Arc::clone(&recorder);
    let router = batch_create(&state, executor).unwrap();
    let input = serde_json::from_str(request).unwrap();
    let result = router.acreate_batch("jobs", input).await;
    let Err(GenericError::Failed(error)) = result else {
        panic!("expected batch error");
    };
    let FailureCause::Class(class) = error.cause else {
        panic!("expected provider exception");
    };
    assert_eq!(class, rejected());
    assert_eq!(recorder.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fallback_selects_backup_group() {
    let state = installed();
    let recorder = Arc::new(Recorder::default());
    *recorder.error.lock().unwrap() = Some(rejected());
    let executor = Arc::clone(&recorder);
    let router = batch_create(&state, executor).unwrap();
    router
        .acreate_batch("jobs", RequestMap::new())
        .await
        .unwrap();
    let calls = recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_deployment(&calls[0], "openai/gpt-4o", "first");
    assert_deployment(&calls[1], "openai/gpt-4o-mini", "second");
    let shared_router = &state.shared.router_completion.get().unwrap().completion;
    let counts = shared_router.counters.lock().unwrap();
    assert_eq!(counts.get("jobs").unwrap().fail, 1);
    assert_eq!(counts.get("openai/gpt-4o-mini").unwrap().success, 1);
}

#[tokio::test(start_paused = true)]
async fn retries_file_in_original_group() {
    let state = installed();
    let recorder = Arc::new(Recorder::default());
    *recorder.error.lock().unwrap() = Some(rejected());
    let executor = Arc::clone(&recorder);
    let router = batch_create(&state, executor).unwrap();
    let request = serde_json::from_str(r#"{"num_retries":1,"input_file_id":"file-1"}"#).unwrap();
    router.acreate_batch("jobs", request).await.unwrap();
    let calls = recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_deployment(&calls[0], "openai/gpt-4o", "first");
    assert_deployment(&calls[1], "openai/gpt-4o", "first");
    assert_eq!(
        calls[1].args.get("input_file_id"),
        Some(&Json::Text(String::from("file-1")))
    );
    let shared_router = &state.shared.router_completion.get().unwrap().completion;
    let counts = shared_router.counters.lock().unwrap();
    assert_eq!(counts.get("jobs").unwrap().fail, 1);
    assert_eq!(
        counts.get("openai/gpt-4o"),
        Some(&CallCounts {
            total: 2,
            success: 1,
            fail: 0
        })
    );
}
