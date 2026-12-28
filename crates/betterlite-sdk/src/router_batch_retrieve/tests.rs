#![cfg(test)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_core::api::passthrough_call::{PassthroughBody, PassthroughReply};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::{HiddenParams, Json};
use rstest::rstest;
use tokio::task::yield_now;

use super::{
    BatchRetrieveError, HealthyAnswer, HealthyDeploymentList, HealthyListError,
    ModelDeploymentList, ModelListError, RouterBatchRetrieve,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::class_status;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use crate::router_completion::ports::DeploymentClients;
use crate::router_completion::types::{Deployment, DeploymentSlot, RouterError};
use crate::router_generic::ports::GenericProviders;

fn deployment(name: &str) -> Deployment {
    Deployment {
        model_name: format!("group-{name}"),
        litellm_params: RequestMap::from([
            (String::from("model"), Json::Text(name.to_owned())),
            (
                String::from("api_base"),
                Json::Text(String::from("configured")),
            ),
            (
                String::from("batch_id"),
                Json::Text(String::from("default")),
            ),
        ]),
        model_info: RequestMap::new(),
    }
}

struct Lists {
    rows: Option<Vec<Deployment>>,
}

impl GenericProviders for Lists {
    fn provider(&self, litellm_params: &RequestMap) -> Option<String> {
        assert_eq!(litellm_params.len(), 1);
        let Json::Text(name) = &litellm_params["model"] else {
            panic!("lookup requires a model");
        };
        assert_ne!(name, "declared");
        (name != "unknown").then(|| format!("provider-{name}"))
    }
}

impl ModelDeploymentList for Lists {
    fn model_list(&self, model_name: Option<&str>) -> Result<Vec<Deployment>, ModelListError> {
        if model_name.is_some() {
            return Err(ModelListError::from(RouterError::from(
                "expected the full catalog",
            )));
        }
        self.rows
            .clone()
            .ok_or_else(|| ModelListError::from(RouterError::from("catalog unavailable")))
    }
}

#[async_trait]
impl HealthyDeploymentList for Lists {
    async fn healthy_deployments(
        &self,
        model: Option<&str>,
        messages: &[Json],
        specific_deployment: Option<bool>,
        request: &RequestMap,
    ) -> Result<HealthyAnswer, HealthyListError> {
        assert_eq!(
            messages,
            [
                serde_json::from_str::<Json>(
                    r#"{"role":"user","content":"retrieve-api-fake-text"}"#,
                )
                .unwrap()
            ]
        );
        assert!(!request.contains_key("specific_deployment"));
        let rows = self
            .rows
            .clone()
            .ok_or_else(|| HealthyListError::from(RouterError::from("selection failed")))?;
        match model.unwrap() {
            "alias" => {
                assert_eq!(specific_deployment, Some(true));
                assert_eq!(request["batch_id"], Json::Text(String::from("input")));
                Ok(HealthyAnswer::One(Box::new(rows.first().unwrap().clone())))
            }
            "pool" => {
                assert_eq!(specific_deployment, Some(false));
                Ok(HealthyAnswer::Many(rows))
            }
            "" => {
                assert_eq!(specific_deployment, None);
                Ok(HealthyAnswer::Many(rows))
            }
            other => panic!("unexpected group {other}"),
        }
    }
}

struct Update;

impl DeploymentClients for Update {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        if !matches!(request.get("original_function"), Some(Json::Text(name)) if name == "aretrieve_batch")
        {
            return Err(RouterError::from("expected a batch retrieval update"));
        }
        if request.contains_key("updated") {
            return Err(RouterError::from("request already updated"));
        }
        if deployment.model_name == "group-rejected" {
            return Err(RouterError::from("update failed"));
        }
        request.insert(
            String::from("updated"),
            Json::Text(deployment.model_name.clone()),
        );
        Ok(())
    }

    fn sync_client(&self, _: &Deployment, _: &RequestMap) -> Json {
        panic!("no sync client")
    }

    fn async_client(&self, _: &Deployment, _: &RequestMap) -> Json {
        panic!("no async client")
    }

    fn slot(
        &self,
        _: &Deployment,
        _: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        Err(RouterError::from("unexpected slot acquisition"))
    }
}

struct NonBatch(Arc<AtomicBool>);

#[async_trait]
impl GenericStream for NonBatch {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        panic!("no stream read")
    }

    async fn close(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<RequestMap>>,
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl GenericCallExecutor for Recorder {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert_eq!(request.call_type, "aretrieve_batch");
        let Json::Text(model) = &request.args["model"] else {
            panic!("deployment model missing");
        };
        if model.starts_with("slow") {
            yield_now().await;
        }
        let outcome = match model.as_str() {
            "slow-error" | "fast-error" => {
                let details = ResponseDetails::<404>::for_provider(model.clone(), None, "openai");
                Err(GenericError::from(ErrorClass::NotFound(Box::new(details))))
            }
            "stream" => Ok(GenericOutcome::Stream(Box::new(NonBatch(Arc::clone(
                &self.closed,
            ))))),
            "bytes" => Ok(GenericOutcome::Bytes(vec![1])),
            "http" => Ok(GenericOutcome::Http(PassthroughReply {
                status: 200,
                headers: Vec::new(),
                body: PassthroughBody::Full(Box::default()),
            })),
            _ => Ok(GenericOutcome::Json(Json::Object(RequestMap::from([(
                String::from("id"),
                Json::Text(model.clone()),
            )])))),
        };
        self.calls.lock().unwrap().push(request.args);
        outcome
    }
}

fn setup(rows: Option<Vec<Deployment>>) -> (RouterBatchRetrieve, Arc<Recorder>) {
    let source = Arc::new(Lists { rows });
    let recorder = Arc::new(Recorder::default());
    let router = RouterBatchRetrieve {
        models: Arc::<Lists>::clone(&source),
        healthy: source,
        clients: Arc::new(Update),
        executor: Arc::<Recorder>::clone(&recorder),
    };
    (router, recorder)
}

#[tokio::test]
async fn requested_single_deployment() {
    let (router, recorder) = setup(Some(vec![deployment("one"), deployment("two")]));
    let request = serde_json::from_str(
        r#"{"batch_id":"input","specific_deployment":true,"custom_llm_provider":"caller","metadata":{"ordinary":true}}"#,
    ).unwrap();
    let answer = router
        .aretrieve_batch(Some("alias"), request)
        .await
        .unwrap();
    assert_eq!(
        answer,
        serde_json::from_str::<Json>(r#"{"id":"one"}"#).unwrap()
    );
    let expected: RequestMap = serde_json::from_str(r#"{
        "model":"one","api_base":"configured","batch_id":"input","custom_llm_provider":"provider-one",
        "metadata":{"ordinary":true},"updated":"group-one","litellm_metadata":{"model_group":"alias"}
    }"#).unwrap();
    assert_eq!(*recorder.calls.lock().unwrap(), [expected]);
}

#[tokio::test]
async fn whole_list_merges_each_copy() {
    let mut first = deployment("declared");
    first.litellm_params.insert(
        String::from("custom_llm_provider"),
        Json::Text(String::from("azure")),
    );
    let mut second = deployment("inferred");
    second.litellm_params.insert(
        String::from("custom_llm_provider"),
        Json::Text(String::new()),
    );
    let (router, recorder) = setup(Some(vec![first, second]));
    let request = serde_json::from_str(
        r#"{
        "specific_deployment":true, "batch_id":"input", "custom_llm_provider":"client",
        "original_function":"prior", "litellm_metadata":{"extra":"keep","model_group":null}
    }"#,
    )
    .unwrap();
    let answer = router.aretrieve_batch(None, request).await.unwrap();
    assert_eq!(
        answer,
        serde_json::from_str::<Json>(r#"{"id":"declared"}"#).unwrap()
    );
    assert_merged_calls(&recorder.calls.lock().unwrap());
}

fn assert_merged_calls(calls: &[RequestMap]) {
    let expected: Vec<RequestMap> = serde_json::from_str(r#"[{
        "model":"declared", "batch_id":"input", "api_base":"configured","specific_deployment":true,
        "custom_llm_provider":"azure", "updated":"group-declared","original_function":"prior",
        "litellm_metadata":{"extra":"keep","model_group":"group-declared"}
    },{
        "model":"inferred", "batch_id":"input", "api_base":"configured","specific_deployment":true,
        "custom_llm_provider":"provider-inferred","updated":"group-inferred","original_function":"prior",
        "litellm_metadata":{"extra":"keep","model_group":"group-inferred"}
    }]"#).unwrap();
    assert_eq!(calls, expected.as_slice());
    let keys: Vec<&str> = calls[0].keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "model",
            "api_base",
            "batch_id",
            "custom_llm_provider",
            "specific_deployment",
            "original_function",
            "litellm_metadata",
            "updated",
        ]
    );
}

#[rstest]
#[case::preserved("known", "known")]
#[case::empty("", "pool")]
#[tokio::test]
async fn group_metadata(#[case] initial: &str, #[case] expected: &str) {
    let (router, recorder) = setup(Some(vec![deployment("other")]));
    let mut request = RequestMap::new();
    request.insert(String::from("specific_deployment"), Json::Bool(false));
    request.insert(
        String::from("litellm_metadata"),
        Json::Object(RequestMap::from([(
            String::from("model_group"),
            Json::Text(initial.to_owned()),
        )])),
    );
    router.aretrieve_batch(Some("pool"), request).await.unwrap();
    let calls = recorder.calls.lock().unwrap();
    let Json::Object(metadata) = &calls[0]["litellm_metadata"] else {
        panic!("no metadata");
    };
    assert_eq!(metadata["model_group"], Json::Text(expected.to_owned()));
}

#[tokio::test]
async fn pool_waits_for_earlier_batch() {
    let rows = ["stream", "slow-first", "second", "third"].map(deployment);
    let (router, recorder) = setup(Some(Vec::from(rows)));
    let request = serde_json::from_str(r#"{"specific_deployment":null}"#).unwrap();
    let batch = router.aretrieve_batch(Some(""), request).await.unwrap();
    assert_eq!(
        batch,
        serde_json::from_str::<Json>(r#"{"id":"slow-first"}"#).unwrap()
    );
    let calls = recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[3]["model"], Json::Text(String::from("slow-first")));
    assert_eq!(
        calls[3]["litellm_metadata"],
        serde_json::from_str::<Json>(r#"{"model_group":""}"#).unwrap()
    );
    assert!(recorder.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn failure_is_local_to_attempt() {
    let mut missing = deployment("missing");
    missing.litellm_params.clear();
    let (router, recorder) = setup(Some(vec![
        missing,
        deployment("unknown"),
        deployment("rejected"),
        deployment("fast-error"),
        deployment("ok"),
    ]));
    let batch = router
        .aretrieve_batch(None, RequestMap::new())
        .await
        .unwrap();
    assert_eq!(
        batch,
        serde_json::from_str::<Json>(r#"{"id":"ok"}"#).unwrap()
    );
    assert_eq!(recorder.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn failure_order_and_status() {
    let (router, recorder) = setup(Some(vec![
        deployment("slow-error"),
        deployment("fast-error"),
    ]));
    let error = router
        .aretrieve_batch(None, RequestMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "fast-error");
    let BatchRetrieveError::Attempt(GenericError::Failed(failure)) = error else {
        panic!("lost provider error");
    };
    let FailureCause::Class(class) = failure.cause else {
        panic!("lost error class");
    };
    assert_eq!(class_status(&class), Some(404));
    assert_eq!(recorder.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn failure_missing_model() {
    let mut row = deployment("missing");
    row.litellm_params =
        serde_json::from_str(r#"{"api_key":"do-not-print","model":null}"#).unwrap();
    let (router, recorder) = setup(Some(vec![row]));
    let error = router
        .aretrieve_batch(None, RequestMap::new())
        .await
        .unwrap_err();
    let rendered = error.to_string();
    assert!(rendered.starts_with("Model not found in litellm_params for deployment: {"));
    assert!(rendered.contains("group-missing"));
    assert!(rendered.contains("REDACTED"));
    assert!(!format!("{error:?}").contains("do-not-print"));
    assert!(recorder.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failure_lists() {
    let (router, recorder) = setup(None);
    let catalog = router
        .aretrieve_batch(None, RequestMap::new())
        .await
        .unwrap_err();
    assert_eq!(catalog.to_string(), "catalog unavailable");
    assert!(matches!(catalog, BatchRetrieveError::Models(_)));
    let healthy = router
        .aretrieve_batch(Some("alias"), RequestMap::new())
        .await
        .unwrap_err();
    assert_eq!(healthy.to_string(), "selection failed");
    assert!(matches!(healthy, BatchRetrieveError::Healthy(_)));
    assert!(recorder.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::empty(vec![], "No healthy deployments found.")]
#[case::non_batch(vec!["stream","bytes","http"], "Unable to find batch in any model. Received errors - []")]
#[case::update(vec!["rejected"], "update failed")]
#[case::mixed(vec!["stream", "fast-error", "http"], "fast-error")]
#[tokio::test]
async fn failure_message(#[case] models: Vec<&str>, #[case] message: &str) {
    let (router, _recorder) = setup(Some(models.into_iter().map(deployment).collect()));
    let error = router
        .aretrieve_batch(None, RequestMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), message);
}

#[rstest]
#[case::selector(
    r#"{"specific_deployment":"yes"}"#,
    "specific_deployment",
    Some("pool")
)]
#[case::metadata(r#"{"litellm_metadata":[]}"#, "litellm_metadata", None)]
#[case::group(
    r#"{"litellm_metadata":{"model_group":true}}"#,
    "litellm_metadata.model_group",
    None
)]
#[tokio::test]
async fn failure_request_type(#[case] input: &str, #[case] key: &str, #[case] model: Option<&str>) {
    let (router, recorder) = setup(Some(vec![deployment("one")]));
    let request = serde_json::from_str(input).unwrap();
    let error = router.aretrieve_batch(model, request).await.unwrap_err();
    assert!(error.to_string().contains(key));
    assert!(recorder.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::model("model", "litellm_params.model")]
#[case::provider("custom_llm_provider", "custom_llm_provider")]
#[tokio::test]
async fn failure_deployment_type(#[case] key: &str, #[case] field: &str) {
    let mut row = deployment("one");
    row.litellm_params.insert(key.to_owned(), Json::Bool(false));
    let (router, recorder) = setup(Some(vec![row]));
    let error = router
        .aretrieve_batch(None, RequestMap::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains(field));
    assert!(recorder.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failure_provider_lookup() {
    let (router, recorder) = setup(Some(vec![deployment("unknown")]));
    let error = router
        .aretrieve_batch(None, RequestMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "No provider for model unknown");
    let BatchRetrieveError::Attempt(GenericError::Failed(failure)) = error else {
        panic!("lost provider lookup error");
    };
    let FailureCause::Class(class) = failure.cause else {
        panic!("lost lookup class");
    };
    assert_eq!(class_status(&class), Some(400));
    assert!(recorder.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failure_empty_healthy_list() {
    let (router, recorder) = setup(Some(Vec::new()));
    let error = router
        .aretrieve_batch(Some(""), RequestMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "No healthy deployments found.");
    assert!(recorder.calls.lock().unwrap().is_empty());
}
