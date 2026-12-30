#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::openai_credentials::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::container_collection_http::{CollectionRequest, CollectionTransport};
use betterlite_core::api::container_create_list::{ContainerCreateCall, ContainerListCall};
use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_router_calls::plan::{ContainerIdDecoder, DecodedContainerId};
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCallError, ContainerCalls as _, ContainerReply, ContainerRouteType,
    ContainerRouterError, ContainerSdkError,
};
use betterlite_core::api::response_id_codecs::container::build_container_id;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::containers::container_file_http::transport::{
    BlockingClient, ClientSource as _, ContainerHttpRequest, ContainerMethod, TransferError,
};
use betterlite_openai::containers::costs::ContainerCosts as _;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use http::{HeaderMap, Method, Uri};
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::args::request_map as sdk_request;
use super::client::ContainerClient;
use super::sdk::ContainerSdk;
use super::stack::{Configs, NoCosts, SessionClock, SessionCosts};
use super::transport::{AsyncTransport, NoBlockingClient};
use super::upload::put_upload;
use super::{DirectContainer, GenericDispatch, RouterContainer, container_executors};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

#[derive(Debug, Clone)]
enum Recorded {
    Create(ContainerCreateCall),
    List(ContainerListCall),
    Retrieve(ContainerFileCall),
    Delete(ContainerFileCall),
    File(String, ContainerFileCall),
    ListFiles(ContainerFileCall),
    Upload(ContainerFileCall),
}

#[derive(Default)]
struct FakeSdk {
    calls: Mutex<Vec<Recorded>>,
    fail: bool,
}

impl FakeSdk {
    fn answer(&self, recorded: Recorded) -> Result<JsonValue, ContainerSdkError> {
        self.record(recorded);
        if self.fail {
            return Err(ContainerSdkError::Class(missing_class()));
        }
        Ok(container_object())
    }

    fn record(&self, recorded: Recorded) {
        self.calls.lock().unwrap().push(recorded);
    }

    fn recorded(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ContainerSdk for FakeSdk {
    async fn create(&self, call: ContainerCreateCall) -> Result<JsonValue, ContainerSdkError> {
        self.answer(Recorded::Create(call))
    }

    async fn list(&self, call: ContainerListCall) -> Result<JsonValue, ContainerSdkError> {
        self.answer(Recorded::List(call))
    }

    async fn retrieve(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.answer(Recorded::Retrieve(call))
    }

    async fn delete(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.answer(Recorded::Delete(call))
    }

    async fn file_call(
        &self,
        endpoint: &str,
        call: ContainerFileCall,
    ) -> Result<ContainerReply, ContainerSdkError> {
        let content = endpoint == "aretrieve_container_file_content";
        let value = self.answer(Recorded::File(endpoint.to_owned(), call))?;
        if content {
            return Ok(ContainerReply::Bytes(b"file bytes".to_vec()));
        }
        Ok(ContainerReply::Json(value))
    }

    async fn list_files(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.answer(Recorded::ListFiles(call))
    }

    async fn upload_file(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.answer(Recorded::Upload(call))
    }
}

#[derive(Default)]
struct FakeDispatch {
    calls: Mutex<Vec<(String, RequestMap)>>,
    fail: bool,
}

#[async_trait]
impl GenericDispatch for FakeDispatch {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        self.calls
            .lock()
            .unwrap()
            .push((call_type.to_owned(), request));
        if self.fail {
            return Err(GenericError::from(missing_class()));
        }
        Ok(GenericOutcome::Json(Json::Text(String::from("routed"))))
    }
}

struct FakeDecoder;

impl ContainerIdDecoder for FakeDecoder {
    fn decode(&self, container_id: &str) -> DecodedContainerId {
        if container_id == "cntr_managed" {
            return DecodedContainerId {
                provider: Some(String::from("azure")),
                model_id: Some(String::from("deployment-1")),
                response_id: String::from("cntr_upstream"),
            };
        }
        DecodedContainerId {
            provider: None,
            model_id: None,
            response_id: container_id.to_owned(),
        }
    }
}

fn container_object() -> JsonValue {
    serde_json::from_str(r#"{"id": "cntr_1", "object": "container"}"#).unwrap()
}

fn missing_class() -> ErrorClass {
    ErrorClass::NotFound(Box::new(ResponseDetails::<404>::for_provider(
        String::from("No such container"),
        Some(String::new()),
        "openai",
    )))
}

fn request_map(text: &str) -> RequestMap {
    let value: JsonValue = serde_json::from_str(text).unwrap();
    serde_json::from_value(value).unwrap()
}

fn call_args(text: &str) -> ContainerCallArgs {
    let JsonValue::Object(fields) = serde_json::from_str::<JsonValue>(text).unwrap() else {
        panic!("the fixture is not an object");
    };
    ContainerCallArgs { fields, file: None }
}

fn upload() -> ContainerFileUpload {
    ContainerFileUpload {
        file_data: FileData::Tuple3 {
            filename: Some(String::from("notes.txt")),
            content: FileBody::Bytes(b"hello\x00world".to_vec()),
            content_type: Some(String::from("text/plain")),
        },
    }
}

fn executor(route: ContainerRouteType, sdk: &Arc<FakeSdk>) -> Arc<dyn GenericCallExecutor> {
    let port: Arc<dyn ContainerSdk> = Arc::<FakeSdk>::clone(sdk);
    let executors = container_executors(&port);
    executors
        .into_iter()
        .find(|(name, _)| name == route.name())
        .map(|(_, found)| found)
        .unwrap()
}

fn wrapper(dispatch: &Arc<FakeDispatch>, sdk: &Arc<FakeSdk>) -> RouterContainer {
    let generic: Arc<dyn GenericDispatch> = Arc::<FakeDispatch>::clone(dispatch);
    let port: Arc<dyn ContainerSdk> = Arc::<FakeSdk>::clone(sdk);
    RouterContainer {
        generic,
        decoder: Arc::new(FakeDecoder),
        sdk: port,
    }
}

async fn run_executor(
    route: ContainerRouteType,
    sdk: &Arc<FakeSdk>,
    map: &str,
) -> Result<GenericOutcome, GenericError> {
    executor(route, sdk)
        .call(GenericRequest {
            call_type: route.name().to_owned(),
            args: request_map(map),
            logging: None,
            caller: None,
        })
        .await
}

#[tokio::test]
async fn executor_create_reads_its_keywords() {
    let sdk = Arc::new(FakeSdk::default());
    let map = r#"{
        "name": "box",
        "file_ids": ["file-1"],
        "custom_llm_provider": "azure",
        "litellm_call_id": "call-1",
        "user_api_key_hash": "hashed"
    }"#;
    let outcome = run_executor(ContainerRouteType::Create, &sdk, map)
        .await
        .unwrap();
    assert!(matches!(outcome, GenericOutcome::Json(Json::Object(_))));
    let recorded = sdk.recorded();
    let [Recorded::Create(call)] = recorded.as_slice() else {
        panic!("one create call");
    };
    assert_eq!(call.name, "box");
    assert_eq!(call.file_ids, Some(vec![String::from("file-1")]));
    assert_eq!(call.custom_llm_provider, "azure");
    assert_eq!(call.litellm_call_id.as_deref(), Some("call-1"));
    assert_eq!(call.timeout, Some(600.0_f64));
    assert_eq!(
        call.extra.get("user_api_key_hash"),
        Some(&Json::Text(String::from("hashed")))
    );
    assert!(!call.extra.contains_key("name"));
}

#[tokio::test]
async fn executor_list_reads_its_keywords() {
    let sdk = Arc::new(FakeSdk::default());
    let map = r#"{
        "after": "cntr_0",
        "limit": 5,
        "order": "asc",
        "model": null,
        "query_params": {"limit": "5"}
    }"#;
    run_executor(ContainerRouteType::List, &sdk, map)
        .await
        .unwrap();
    let recorded = sdk.recorded();
    let [Recorded::List(call)] = recorded.as_slice() else {
        panic!("one list call");
    };
    assert_eq!(call.after.as_deref(), Some("cntr_0"));
    assert_eq!(call.limit, Some(5));
    assert_eq!(call.order.as_deref(), Some("asc"));
    assert_eq!(call.custom_llm_provider, "openai");
    assert!(call.extra.contains_key("query_params"));
    assert_eq!(call.extra.get("model"), Some(&Json::Null));
}

#[rstest]
#[case::retrieve(ContainerRouteType::Retrieve)]
#[case::delete(ContainerRouteType::Delete)]
#[tokio::test]
async fn executor_item_calls(#[case] route: ContainerRouteType) {
    let sdk = Arc::new(FakeSdk::default());
    let map = r#"{"container_id": "cntr_1", "model_id": "deployment-1"}"#;
    run_executor(route, &sdk, map).await.unwrap();
    let recorded = sdk.recorded();
    let call = match (route, recorded.as_slice()) {
        (ContainerRouteType::Retrieve, [Recorded::Retrieve(call)])
        | (ContainerRouteType::Delete, [Recorded::Delete(call)]) => call.clone(),
        other => panic!("unexpected calls {other:?}"),
    };
    assert_eq!(call.container_id.as_deref(), Some("cntr_1"));
    assert_eq!(call.timeout, Some(Duration::from_secs(600)));
    assert_eq!(
        call.extra.get("model_id"),
        Some(&Json::Text(String::from("deployment-1")))
    );
}

#[rstest]
#[case::upload(ContainerRouteType::UploadFile)]
#[case::list_files(ContainerRouteType::ListFiles)]
#[case::retrieve_file(ContainerRouteType::RetrieveFile)]
#[case::delete_file(ContainerRouteType::DeleteFile)]
#[tokio::test]
async fn executor_file_calls_take_the_generated_function(#[case] route: ContainerRouteType) {
    let sdk = Arc::new(FakeSdk::default());
    let map = r#"{"container_id": "cntr_1", "file_id": "cfile_1", "limit": 2}"#;
    let outcome = run_executor(route, &sdk, map).await.unwrap();
    assert!(matches!(outcome, GenericOutcome::Json(_)));
    let recorded = sdk.recorded();
    let [Recorded::File(endpoint, call)] = recorded.as_slice() else {
        panic!("one file call");
    };
    assert_eq!(endpoint, route.name());
    assert_eq!(call.file_id.as_deref(), Some("cfile_1"));
    assert_eq!(call.limit, Some(2));
}

#[tokio::test]
async fn executor_content_comes_back_as_bytes() {
    let sdk = Arc::new(FakeSdk::default());
    let map = r#"{"container_id": "cntr_1", "file_id": "cfile_1"}"#;
    let outcome = run_executor(ContainerRouteType::RetrieveFileContent, &sdk, map)
        .await
        .unwrap();
    let GenericOutcome::Bytes(bytes) = outcome else {
        panic!("content is bytes");
    };
    assert_eq!(bytes, b"file bytes".to_vec());
}

#[rstest]
#[case::limit_text(r#"{"limit": "five"}"#, "limit")]
#[case::after_number(r#"{"after": 3}"#, "after")]
#[case::query_bool(r#"{"extra_query": {"flag": true}}"#, "flag")]
#[case::headers_number(r#"{"extra_headers": {"x-a": 1}}"#, "extra_headers")]
#[tokio::test]
async fn executor_names_a_bad_argument(#[case] map: &str, #[case] key: &str) {
    let sdk = Arc::new(FakeSdk::default());
    let Err(GenericError::Failed(failure)) =
        run_executor(ContainerRouteType::List, &sdk, map).await
    else {
        panic!("a bad keyword fails the call");
    };
    let FailureCause::Argument { key: named, .. } = &failure.cause else {
        panic!("the failure names the argument");
    };
    assert_eq!(named, key);
    assert!(sdk.recorded().is_empty());
}

#[tokio::test]
async fn executor_create_needs_a_name() {
    let sdk = Arc::new(FakeSdk::default());
    let map = r#"{"file_ids": ["file-1"]}"#;
    let Err(GenericError::Failed(failure)) =
        run_executor(ContainerRouteType::Create, &sdk, map).await
    else {
        panic!("a create call without a name fails");
    };
    assert!(matches!(&failure.cause, FailureCause::Argument { key, .. } if key == "name"));
    assert!(sdk.recorded().is_empty());
}

#[tokio::test]
async fn executor_keeps_the_sdk_class() {
    let sdk = Arc::new(FakeSdk {
        calls: Mutex::new(Vec::new()),
        fail: true,
    });
    let Err(GenericError::Failed(failure)) =
        run_executor(ContainerRouteType::Create, &sdk, r#"{"name": "box"}"#).await
    else {
        panic!("the SDK failure fails the call");
    };
    assert!(matches!(&failure.cause, FailureCause::Class(class) if *class == missing_class()));
}

#[test]
fn executor_list_has_every_route_type() {
    let port: Arc<dyn ContainerSdk> = Arc::new(FakeSdk::default());
    let names: Vec<String> = container_executors(&port)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let expected: Vec<String> = ContainerRouteType::ALL
        .into_iter()
        .map(|route| route.name().to_owned())
        .collect();
    assert_eq!(names, expected);
}

#[tokio::test]
async fn wrapper_direct_plan_drops_client_and_keeps_the_provider() {
    let dispatch = Arc::new(FakeDispatch::default());
    let sdk = Arc::new(FakeSdk::default());
    let args = call_args(r#"{"name": "box", "client": "pooled", "custom_llm_provider": "azure"}"#);
    let reply = wrapper(&dispatch, &sdk)
        .call(ContainerRouteType::Create, args)
        .await
        .unwrap();
    assert!(matches!(reply, ContainerReply::Json(_)));
    assert!(dispatch.calls.lock().unwrap().is_empty());
    let recorded = sdk.recorded();
    let [Recorded::Create(call)] = recorded.as_slice() else {
        panic!("one create call");
    };
    assert_eq!(call.custom_llm_provider, "azure");
    assert!(!call.extra.contains_key("client"));
}

#[tokio::test]
async fn wrapper_named_model_goes_through_the_generic_call() {
    let dispatch = Arc::new(FakeDispatch::default());
    let sdk = Arc::new(FakeSdk::default());
    let args =
        call_args(r#"{"model": "gpt-4o", "client": "pooled", "custom_llm_provider": "openai"}"#);
    let reply = wrapper(&dispatch, &sdk)
        .call(ContainerRouteType::List, args)
        .await
        .unwrap();
    assert_eq!(
        reply,
        ContainerReply::Json(JsonValue::String(String::from("routed")))
    );
    let calls = dispatch.calls.lock().unwrap();
    let [(call_type, map)] = calls.as_slice() else {
        panic!("one generic call");
    };
    assert_eq!(call_type, "alist_containers");
    assert_eq!(map.get("model"), Some(&Json::Text(String::from("gpt-4o"))));
    assert_eq!(
        map.get("passthrough_on_no_deployment"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        map.get("custom_llm_provider"),
        Some(&Json::Text(String::from("openai")))
    );
    assert!(!map.contains_key("client"));
    assert!(sdk.recorded().is_empty());
}

#[tokio::test]
async fn wrapper_managed_id_picks_its_deployment() {
    let dispatch = Arc::new(FakeDispatch::default());
    let sdk = Arc::new(FakeSdk::default());
    let args = call_args(r#"{"container_id": "cntr_managed", "custom_llm_provider": "openai"}"#);
    wrapper(&dispatch, &sdk)
        .call(ContainerRouteType::Retrieve, args)
        .await
        .unwrap();
    let calls = dispatch.calls.lock().unwrap();
    let [(_, map)] = calls.as_slice() else {
        panic!("one generic call");
    };
    assert_eq!(
        map.get("model"),
        Some(&Json::Text(String::from("deployment-1")))
    );
    assert_eq!(
        map.get("passthrough_on_no_deployment"),
        Some(&Json::Bool(false))
    );
    assert_eq!(
        map.get("container_id"),
        Some(&Json::Text(String::from("cntr_upstream")))
    );
    assert_eq!(
        map.get("custom_llm_provider"),
        Some(&Json::Text(String::from("azure")))
    );
}

#[tokio::test]
async fn wrapper_upload_round_trips_through_base64() {
    let dispatch = Arc::new(FakeDispatch::default());
    let sdk = Arc::new(FakeSdk::default());
    let mut args = call_args(r#"{"container_id": "cntr_1", "model": "gpt-4o"}"#);
    args.file = Some(upload());
    wrapper(&dispatch, &sdk)
        .call(ContainerRouteType::UploadFile, args)
        .await
        .unwrap();
    let map = {
        let calls = dispatch.calls.lock().unwrap();
        let [(_, map)] = calls.as_slice() else {
            panic!("one generic call");
        };
        map.clone()
    };
    assert!(matches!(map.get("file"), Some(Json::Object(_))));
    executor(ContainerRouteType::UploadFile, &sdk)
        .call(GenericRequest {
            call_type: String::from("aupload_container_file"),
            args: map,
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    let recorded = sdk.recorded();
    let [Recorded::File(_, call)] = recorded.as_slice() else {
        panic!("one file call");
    };
    assert_eq!(call.file, Some(upload()));
    assert!(!call.extra.contains_key("file"));
}

#[tokio::test]
async fn wrapper_returns_the_router_class_unchanged() {
    let dispatch = Arc::new(FakeDispatch {
        calls: Mutex::new(Vec::new()),
        fail: true,
    });
    let sdk = Arc::new(FakeSdk::default());
    let error = wrapper(&dispatch, &sdk)
        .call(
            ContainerRouteType::List,
            call_args(r#"{"model": "gpt-4o"}"#),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        ContainerCallError::Router(ContainerRouterError::Class(class)) if *class == missing_class()
    ));
}

#[tokio::test]
async fn wrapper_returns_the_sdk_class_unchanged() {
    let dispatch = Arc::new(FakeDispatch::default());
    let sdk = Arc::new(FakeSdk {
        calls: Mutex::new(Vec::new()),
        fail: true,
    });
    let error = wrapper(&dispatch, &sdk)
        .call(ContainerRouteType::Create, call_args(r#"{"name": "box"}"#))
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        ContainerCallError::Sdk(ContainerSdkError::Class(class)) if *class == missing_class()
    ));
}

#[rstest]
#[case::list_files(ContainerRouteType::ListFiles, "list_files")]
#[case::upload(ContainerRouteType::UploadFile, "upload")]
#[case::create(ContainerRouteType::Create, "create")]
#[case::list(ContainerRouteType::List, "list")]
#[case::retrieve(ContainerRouteType::Retrieve, "retrieve")]
#[case::delete(ContainerRouteType::Delete, "delete")]
#[tokio::test]
async fn direct_calls_the_module_function(
    #[case] route: ContainerRouteType,
    #[case] function: &str,
) {
    let sdk = Arc::new(FakeSdk::default());
    let port: Arc<dyn ContainerSdk> = Arc::<FakeSdk>::clone(&sdk);
    let mut args = call_args(r#"{"container_id": "cntr_1", "name": "box"}"#);
    args.file = Some(upload());
    DirectContainer { sdk: port }
        .call(route, args)
        .await
        .unwrap();
    let called = match sdk.recorded().as_slice() {
        [Recorded::ListFiles(call)] => {
            assert_eq!(call.container_id.as_deref(), Some("cntr_1"));
            "list_files"
        }
        [Recorded::Upload(call)] => {
            assert_eq!(call.file, Some(upload()));
            "upload"
        }
        [Recorded::Create(_)] => "create",
        [Recorded::List(_)] => "list",
        [Recorded::Retrieve(_)] => "retrieve",
        [Recorded::Delete(_)] => "delete",
        other => panic!("unexpected calls {other:?}"),
    };
    assert_eq!(called, function);
}

#[rstest]
#[case::retrieve_file(ContainerRouteType::RetrieveFile)]
#[case::delete_file(ContainerRouteType::DeleteFile)]
#[case::file_content(ContainerRouteType::RetrieveFileContent)]
#[tokio::test]
async fn direct_answers_unavailable_for_the_missing_three(#[case] route: ContainerRouteType) {
    let sdk = Arc::new(FakeSdk::default());
    let port: Arc<dyn ContainerSdk> = Arc::<FakeSdk>::clone(&sdk);
    let error = DirectContainer { sdk: port }
        .call(route, call_args(r#"{"container_id": "cntr_1"}"#))
        .await
        .unwrap_err();
    let ContainerCallError::Unavailable(name) = error else {
        panic!("the module has no such function");
    };
    assert_eq!(name, route.name());
    assert!(sdk.recorded().is_empty());
}

const PAGE: &str = r#"{"object":"list","data":[],"has_more":false}"#;
const ITEM: &str = r#"{"id":"native","object":"container","created_at":3,"status":"running"}"#;
const DELETED: &str = r#"{"id":"native","object":"container.deleted","deleted":true}"#;
const FILE: &str = r#"{"id":"f1","object":"container.file","container_id":"native","created_at":3,"path":"notes.txt","source":"user"}"#;
const REMOVED: &str = r#"{"id":"f1","object":"container.file.deleted","deleted":true}"#;

fn transport() -> AsyncTransport {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    AsyncTransport {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        deadline: Duration::from_secs(5),
    }
}

#[test]
fn executor_transport_is_async_only() {
    let source = transport();
    assert!(matches!(
        source.blocking_client(None),
        Err(PoolError::Closed)
    ));
    let client = source.async_client(None).unwrap();
    assert_eq!(client.deadline, source.deadline);
    assert!(Arc::ptr_eq(&source.client.policy, &client.client.policy));
}

#[tokio::test]
async fn executor_blocking_sends_are_closed() {
    let request = ContainerHttpRequest {
        method: ContainerMethod::Get,
        url: String::from("https://example.test/containers"),
        headers: BTreeMap::new(),
        query: Vec::new(),
        file: None,
    };
    assert!(matches!(
        BlockingClient::send(&NoBlockingClient, &request),
        Err(TransferError::Transport(TransportError::Closed))
    ));
    let collection = CollectionRequest {
        method: request.method,
        url: request.url,
        headers: request.headers,
        query: request.query,
        body: None,
        timeout: None,
    };
    assert!(matches!(
        CollectionTransport::send(&NoBlockingClient, &collection).await,
        Err(TransferError::Transport(TransportError::Closed))
    ));
}

fn live_sdk() -> Arc<dyn ContainerSdk> {
    Arc::new(ContainerClient {
        configs: Configs::new(
            Settings {
                api_base: String::from("http://127.0.0.1:1/v1"),
                organization: None,
            },
            LiteLlmGlobals::default(),
            None,
            Arc::new(NoCosts),
        ),
        transport: transport(),
        timeout_seconds: 30.0_f64,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        clock: SessionClock::start(),
    })
}

#[rstest]
#[case::create(ContainerRouteType::Create, ITEM, "container")]
#[case::list(ContainerRouteType::List, PAGE, "list")]
#[case::retrieve(ContainerRouteType::Retrieve, ITEM, "container")]
#[case::delete(ContainerRouteType::Delete, DELETED, "container.deleted")]
#[case::files(ContainerRouteType::ListFiles, PAGE, "list")]
#[case::upload(ContainerRouteType::UploadFile, FILE, "container.file")]
#[tokio::test]
async fn direct_sdk_mock_replies(
    #[case] route: ContainerRouteType,
    #[case] mock: &str,
    #[case] kind: &str,
) {
    let mut args =
        call_args(r#"{"container_id":"native","name":"box","custom_llm_provider":"unconfigured"}"#);
    args.fields.insert(
        "mock_response".to_owned(),
        serde_json::from_str(mock).unwrap(),
    );
    args.file = Some(upload());
    let reply = DirectContainer { sdk: live_sdk() }
        .call(route, args)
        .await
        .unwrap();
    let ContainerReply::Json(value) = reply else {
        panic!("expected an SDK object");
    };
    assert_eq!(value["object"], kind);
}

#[rstest]
#[case::metadata(
    ContainerRouteType::Delete,
    r#"{"container_id":"native","litellm_metadata":42}"#,
    "litellm_metadata"
)]
#[case::missing_id(ContainerRouteType::Retrieve, "{}", "container_id")]
#[case::missing_file(ContainerRouteType::UploadFile, r#"{"container_id":"native"}"#, "file")]
#[tokio::test]
async fn direct_sdk_required_arguments(
    #[case] route: ContainerRouteType,
    #[case] args: &str,
    #[case] expected: &str,
) {
    let error = DirectContainer { sdk: live_sdk() }
        .call(route, call_args(args))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ContainerCallError::Sdk(ContainerSdkError::Argument { key, .. }) if key == expected)
    );
}

async fn upstream(method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> &'static [u8] {
    assert_eq!(headers["authorization"], "Bearer test-key");
    match (method.as_str(), uri.path()) {
        ("GET", "/v1/containers/native/files/f1/content") => b"\x00\xff",
        ("GET", "/v1/containers/native/files/f1") => FILE.as_bytes(),
        ("DELETE", "/v1/containers/native/files/f1") => REMOVED.as_bytes(),
        ("GET", "/v1/containers/native/files") => {
            assert_eq!(uri.query(), Some("limit=4"));
            PAGE.as_bytes()
        }
        ("POST", "/v1/containers/native/files") => {
            assert!(body.windows(11).any(|window| window == b"hello\x00world"));
            FILE.as_bytes()
        }
        ("GET", "/v1/containers/native") => ITEM.as_bytes(),
        ("DELETE", "/v1/containers/native") => DELETED.as_bytes(),
        ("GET", "/v1/containers") => PAGE.as_bytes(),
        ("POST", "/v1/containers") => {
            let value: JsonValue = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["name"], "box");
            ITEM.as_bytes()
        }
        other => panic!("unexpected upstream request {other:?}"),
    }
}

async fn live_args() -> (ContainerCallArgs, JoinSet<()>) {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(socket, Router::new().fallback(upstream))
            .await
            .unwrap();
    });
    let mut args = call_args(
        r#"{"api_key":"test-key","container_id":"native","file_id":"f1","name":"box","limit":4,"litellm_metadata":{"tag":"example"},"litellm_call_id":"id-1"}"#,
    );
    args.fields.insert(
        "api_base".to_owned(),
        JsonValue::String(format!("http://{address}/v1")),
    );
    (args, tasks)
}

#[rstest]
#[case::create(ContainerRouteType::Create, "container")]
#[case::list(ContainerRouteType::List, "list")]
#[case::retrieve(ContainerRouteType::Retrieve, "container")]
#[case::delete(ContainerRouteType::Delete, "container.deleted")]
#[case::files(ContainerRouteType::ListFiles, "list")]
#[case::upload(ContainerRouteType::UploadFile, "container.file")]
#[case::file(ContainerRouteType::RetrieveFile, "container.file")]
#[case::remove(ContainerRouteType::DeleteFile, "container.file.deleted")]
#[case::content(ContainerRouteType::RetrieveFileContent, "bytes")]
#[tokio::test]
async fn executor_sdk_provider_replies(#[case] route: ContainerRouteType, #[case] expected: &str) {
    let (input, _tasks) = live_args().await;
    let mut args = sdk_request(input.fields).unwrap();
    if route == ContainerRouteType::UploadFile {
        put_upload(&mut args, &upload()).unwrap();
    }
    let (call_type, registered) = container_executors(&live_sdk())
        .into_iter()
        .find(|(name, _)| name == route.name())
        .unwrap();
    let reply = registered
        .call(GenericRequest {
            call_type,
            args,
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    match reply {
        GenericOutcome::Json(Json::Object(value)) => {
            assert_eq!(value["object"], Json::Text(expected.to_owned()));
        }
        GenericOutcome::Bytes(bytes) => {
            assert_eq!(expected, "bytes");
            assert_eq!(bytes, [0_u8, 255]);
        }
        GenericOutcome::Json(_) | GenericOutcome::Http(_) | GenericOutcome::Stream(_) => {
            panic!("unexpected provider reply")
        }
    }
}

#[rstest]
#[case::files(ContainerRouteType::ListFiles, "list")]
#[case::upload(ContainerRouteType::UploadFile, "container.file")]
#[tokio::test]
async fn direct_sdk_file_requests(#[case] route: ContainerRouteType, #[case] expected: &str) {
    let (mut args, _tasks) = live_args().await;
    args.file = Some(upload());
    let reply = DirectContainer { sdk: live_sdk() }
        .call(route, args)
        .await
        .unwrap();
    let ContainerReply::Json(value) = reply else {
        panic!("expected an SDK object");
    };
    assert_eq!(value["object"], expected);
}

#[test]
fn executor_session_price_uses_the_supplied_catalog() {
    let costs = SessionCosts(|sessions: u32, provider: &str| {
        assert_eq!(sessions, 1);
        assert_eq!(provider, "openai");
        Some(Decimal::new(3, 2))
    });
    assert_eq!(costs.code_interpreter_cost(1, "openai"), Decimal::new(3, 2));
    assert_eq!(format!("{costs:?}"), "SessionCosts { .. }");
    let missing = SessionCosts(|_: u32, _: &str| None::<Decimal>);
    assert_eq!(missing.code_interpreter_cost(1, "openai"), Decimal::ZERO);
}

#[tokio::test]
async fn executor_sdk_preserves_provider_failure() {
    let router = RouterContainer {
        generic: Arc::new(FakeDispatch::default()),
        decoder: Arc::new(FakeDecoder),
        sdk: live_sdk(),
    };
    let args = call_args(r#"{"container_id":"native","custom_llm_provider":"unconfigured"}"#);
    let error = router
        .call(ContainerRouteType::ListFiles, args)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ContainerCallError::Sdk(ContainerSdkError::Class(ErrorClass::BadRequest(_)))
    ));
}

#[rstest]
#[case::azure("azure", String::from("native"))]
#[case::azure_text("azure_text", String::from("native"))]
#[case::managed("openai", build_container_id(Some("azure"), None, "native"))]
#[tokio::test]
async fn direct_upload_needs_a_configured_provider(
    #[case] provider: &str,
    #[case] container_id: String,
) {
    let mut args = call_args(r#"{"api_base":"http://127.0.0.1:1"}"#);
    args.fields
        .insert("container_id".to_owned(), JsonValue::String(container_id));
    args.fields.insert(
        "custom_llm_provider".to_owned(),
        JsonValue::String(provider.to_owned()),
    );
    args.file = Some(upload());
    let error = DirectContainer { sdk: live_sdk() }
        .call(ContainerRouteType::UploadFile, args)
        .await
        .unwrap_err();
    let ContainerCallError::Sdk(ContainerSdkError::Class(ErrorClass::BadRequest(details))) = error
    else {
        panic!("expected a bad request for an unconfigured container provider");
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("azure"));
    assert!(details.message.contains("custom_llm_provider"));
}
