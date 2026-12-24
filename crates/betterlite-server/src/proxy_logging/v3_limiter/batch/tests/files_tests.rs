use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_auth::rejection_provider::{DeploymentSnapshot, SnapshotError};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::resource_sdk_settings::Settings as ConfiguredSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::batch_input_accounting::ports::{BatchFileFetch, BatchFileSource as _};
use betterlite_core::api::file_routing_ids::RoutingIdType;
use betterlite_core::api::file_routing_ids::routing::encode_file_id_with_model;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::transport::{FileTransport, StreamReply};
use betterlite_rate_limit::request_stash::RequestStashSlot;
use http::HeaderMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use super::super::install::BatchPorts;
use super::super::ports::files::{FileSourceError, ProviderFileRuntime, ProviderFileSource};
use super::super::ports::inputs::RouterCredentials;
use super::{
    AllowAccess, assert_batch_rejection, assert_counter, auth, batch_data, dual, hook_request,
    limiter_inputs, limiter_with_ports, provider_request,
};
use crate::proxy_logging::v3_limiter::v3_limiter_with_runtime;

const FILE: &str = r#"{"custom_id":"c1","body":{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"max_tokens":5}}
"#;

#[derive(Clone)]
struct RecordedRequest {
    url: String,
    authorization: Option<String>,
    organization: Option<String>,
}

#[derive(Clone)]
enum StubReply {
    Content(Vec<u8>),
    Status(u16, Vec<u8>),
    Closed,
}

#[derive(Clone)]
struct StubTransport {
    reply: StubReply,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl FileTransport for StubTransport {
    fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        let recorded = RecordedRequest {
            url: request.url.to_string(),
            authorization: request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            organization: request
                .headers
                .get("openai-organization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        };
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(recorded);
        let reply = match &self.reply {
            StubReply::Content(body) => Ok(UpstreamResponse {
                status: 200_u16,
                headers: HeaderMap::new(),
                body: body.clone(),
            }),
            StubReply::Status(status, body) => Ok(UpstreamResponse {
                status: *status,
                headers: HeaderMap::new(),
                body: body.clone(),
            }),
            StubReply::Closed => Err(TransportError::Closed),
        };
        ready(reply)
    }

    fn send_stream(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<StreamReply, TransportError>> + Send {
        ready(Err(TransportError::Closed))
    }
}

fn stub_source(
    reply: StubReply,
    environment: BTreeMap<String, String>,
    settings: ResourceSdkSettings,
) -> (
    ProviderFileSource<StubTransport>,
    Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let transport = StubTransport {
        reply,
        requests: Arc::clone(&requests),
    };
    let source = ProviderFileSource {
        transport: Some(transport),
        environment,
        settings,
    };
    (source, requests)
}

fn configured_settings(
    api_key: Option<&str>,
    openai_key: Option<&str>,
    api_base: Option<&str>,
    organization: Option<&str>,
) -> ConfiguredSettings {
    ConfiguredSettings {
        api_base: api_base.map(str::to_owned),
        api_version: None,
        api_key: api_key.map(SecretString::from),
        openai_key: openai_key.map(SecretString::from),
        azure_key: None,
        azure_ad_token: None,
        organization: organization.map(str::to_owned),
        vertex_project: None,
        vertex_location: None,
        openai_base_url: None,
        openai_api_base: None,
        openai_api_key: None,
        openai_organization: None,
        azure_api_base: None,
        azure_api_version: None,
        azure_openai_api_key: None,
        azure_api_key: None,
        vertexai_project: None,
        vertexai_location: None,
        vertexai_credentials: None,
    }
}

#[tokio::test]
async fn batch_limiter_provider_source_reads_with_env_api_key() {
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let (source, requests) = stub_source(
        StubReply::Content(b"file-body".to_vec()),
        environment,
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let params = JsonObject::new();
    let fetched = source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap();
    assert_eq!(fetched, BatchFileFetch::Content(b"file-body".to_vec()));
    let recorded = requests.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.len(), 1_usize);
    assert_eq!(
        recorded[0].url,
        "https://api.openai.com/v1/files/file-1/content"
    );
    assert_eq!(recorded[0].authorization.as_deref(), Some("Bearer env-key"));
    assert_eq!(recorded[0].organization, None);
}

#[tokio::test]
async fn batch_limiter_provider_source_reads_with_env_base_and_organization() {
    let environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "env-key".to_owned()),
        (
            "OPENAI_BASE_URL".to_owned(),
            "https://base.example/v1".to_owned(),
        ),
        (
            "OPENAI_API_BASE".to_owned(),
            "https://api-base.example/v1".to_owned(),
        ),
        ("OPENAI_ORGANIZATION".to_owned(), "env-org".to_owned()),
    ]);
    let (source, requests) = stub_source(
        StubReply::Content(b"data".to_vec()),
        environment,
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let params = JsonObject::new();
    source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap();
    let recorded = requests.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        recorded[0].url,
        "https://base.example/v1/files/file-1/content"
    );
    assert_eq!(recorded[0].authorization.as_deref(), Some("Bearer env-key"));
    assert_eq!(recorded[0].organization.as_deref(), Some("env-org"));
}

#[tokio::test]
async fn batch_limiter_provider_source_falls_back_to_openai_api_base() {
    let environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "env-key".to_owned()),
        ("OPENAI_BASE_URL".to_owned(), String::new()),
        (
            "OPENAI_API_BASE".to_owned(),
            "https://api-base.example/v1".to_owned(),
        ),
    ]);
    let (source, requests) = stub_source(
        StubReply::Content(b"data".to_vec()),
        environment,
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let params = JsonObject::new();
    source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap();
    let recorded = requests.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        recorded[0].url,
        "https://api-base.example/v1/files/file-1/content"
    );
}

async fn fetch_with_configured_settings(
    file_id: &str,
    params: &JsonObject,
) -> Vec<RecordedRequest> {
    let configured = configured_settings(
        Some("litellm-key"),
        Some("openai-key"),
        Some("https://litellm.example/v1"),
        Some("litellm-org"),
    );
    let environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "env-key".to_owned()),
        (
            "OPENAI_BASE_URL".to_owned(),
            "https://env.example/v1".to_owned(),
        ),
        ("OPENAI_ORGANIZATION".to_owned(), "env-org".to_owned()),
    ]);
    let (source, requests) = stub_source(
        StubReply::Content(b"data".to_vec()),
        environment,
        ResourceSdkSettings::from(configured),
    );
    source
        .fetch(provider_request(file_id, params))
        .await
        .unwrap();
    let recorded = requests.lock().unwrap_or_else(PoisonError::into_inner);
    recorded.clone()
}

#[tokio::test]
async fn batch_limiter_provider_source_prefers_params_over_settings_and_env() {
    let params = JsonObject::from([
        ("api_key".to_owned(), Json::Text("param-key".to_owned())),
        (
            "api_base".to_owned(),
            Json::Text("https://param.example/v1".to_owned()),
        ),
        (
            "organization".to_owned(),
            Json::Text("param-org".to_owned()),
        ),
    ]);
    let recorded = fetch_with_configured_settings("file-1", &params).await;
    assert_eq!(recorded.len(), 1_usize);
    assert_eq!(
        recorded[0].url,
        "https://param.example/v1/files/file-1/content"
    );
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some("Bearer param-key")
    );
    assert_eq!(recorded[0].organization.as_deref(), Some("param-org"));
}

#[tokio::test]
async fn batch_limiter_provider_source_prefers_settings_over_env() {
    let empty = JsonObject::new();
    let recorded = fetch_with_configured_settings("file-2", &empty).await;
    assert_eq!(recorded.len(), 1_usize);
    assert_eq!(
        recorded[0].url,
        "https://litellm.example/v1/files/file-2/content"
    );
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some("Bearer litellm-key")
    );
    assert_eq!(recorded[0].organization.as_deref(), Some("litellm-org"));
}

#[tokio::test]
async fn batch_limiter_provider_source_prefers_openai_key_before_env() {
    let configured = configured_settings(None, Some("openai-key"), None, None);
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let (source, requests) = stub_source(
        StubReply::Content(b"data".to_vec()),
        environment,
        ResourceSdkSettings::from(configured),
    );
    let params = JsonObject::new();
    source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap();
    let recorded = requests.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some("Bearer openai-key")
    );
}

#[rstest]
#[case::custom_provider("custom_llm_provider", Json::Bool(true))]
#[case::api_key("api_key", Json::Bool(true))]
#[case::api_base("api_base", Json::Number(Number::from(1_i64)))]
#[case::organization("organization", Json::List(Vec::new()))]
#[tokio::test]
async fn batch_limiter_provider_source_rejects_invalid_fetch_parameters(
    #[case] field: &str,
    #[case] value: Json,
) {
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let (source, requests) = stub_source(
        StubReply::Content(b"data".to_vec()),
        environment,
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let params = JsonObject::from([(field.to_owned(), value)]);
    let failure = source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        FileSourceError::InvalidParameter { field: rejected } if rejected == field
    ));
    assert!(
        requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn batch_limiter_provider_source_default_has_no_transport() {
    let source = ProviderFileSource::<ProxiedClient>::default();
    let params = JsonObject::from([("api_key".to_owned(), Json::Text("secret".to_owned()))]);
    let failure = source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap_err();
    assert!(matches!(failure, FileSourceError::ClientUnavailable));
}

#[tokio::test]
async fn batch_limiter_provider_source_maps_file_failures() {
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let params = JsonObject::new();
    let (status_source, _) = stub_source(
        StubReply::Status(503_u16, b"unavailable".to_vec()),
        environment.clone(),
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let status_error = status_source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap_err();
    assert!(matches!(
        status_error,
        FileSourceError::Files(FilesError::Status(status)) if status.status == 503_u16
    ));
    let (closed_source, closed_requests) = stub_source(
        StubReply::Closed,
        environment,
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let closed_error = closed_source
        .fetch(provider_request("file-1", &params))
        .await
        .unwrap_err();
    assert!(matches!(
        closed_error,
        FileSourceError::Files(FilesError::Transport { .. })
    ));
    assert_eq!(
        closed_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len(),
        1_usize
    );
}

#[tokio::test]
async fn batch_limiter_provider_status_failure_passes_pre_call() {
    let cache = dual();
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let (source, requests) = stub_source(
        StubReply::Status(503_u16, b"down".to_vec()),
        environment,
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let limiter = limiter_with_ports(
        limiter_inputs(Arc::clone(&cache)),
        BatchPorts {
            files: source,
            access: AllowAccess,
            counter: None,
        },
    );
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await
        .unwrap();
    assert_eq!(
        requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len(),
        1_usize
    );
    assert_eq!(cache.get_cache("{api_key:key-1}:tokens", true), None);
}

#[tokio::test]
async fn batch_limiter_provider_transport_failure_passes_pre_call() {
    let cache = dual();
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let (source, requests) = stub_source(
        StubReply::Closed,
        environment,
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let limiter = limiter_with_ports(
        limiter_inputs(Arc::clone(&cache)),
        BatchPorts {
            files: source,
            access: AllowAccess,
            counter: None,
        },
    );
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await
        .unwrap();
    assert_eq!(
        requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len(),
        1_usize
    );
    assert_eq!(cache.get_cache("{api_key:key-1}:tokens", true), None);
}

struct ProductionSnapshot;

impl DeploymentSnapshot for ProductionSnapshot {
    fn model_list(&self) -> Result<Option<Arc<[Json]>>, SnapshotError> {
        let model = Json::Text("gpt-4o".to_owned());
        let params = JsonObject::from([("model".to_owned(), model.clone())]);
        let row = Json::Object(JsonObject::from([
            ("model_name".to_owned(), model),
            ("litellm_params".to_owned(), Json::Object(params)),
        ]));
        Ok(Some(Arc::from(vec![row])))
    }
}

#[tokio::test]
async fn batch_limiter_production_row_credentials_cannot_authenticate_provider_read() {
    let snapshot: Arc<dyn DeploymentSnapshot> = Arc::new(ProductionSnapshot);
    let credentials = RouterCredentials(Some(snapshot))
        .credentials_with_provider("gpt-4o", None)
        .unwrap()
        .unwrap();
    let (source, requests) = stub_source(
        StubReply::Content(FILE.as_bytes().to_vec()),
        BTreeMap::new(),
        ResourceSdkSettings::from(ConfiguredSettings::default()),
    );
    let failure = source
        .fetch(provider_request("file-1", &credentials))
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        FileSourceError::Files(FilesError::NotInitialized)
    ));
    assert!(
        requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

fn local_runtime(address: SocketAddr) -> ProviderFileRuntime {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "litellm_settings:\n  api_base: http://{address}/v1\n  api_key: runtime-key\nenvironment_variables:\n  OPENAI_ORGANIZATION: runtime-org\n"
    ))
    .unwrap();
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    ProviderFileRuntime::from_config(&config, client, policy)
}

async fn assert_runtime_charge(mut data: RequestData) {
    let server = serve(reply("200 OK", &[], FILE), Duration::ZERO).unwrap();
    let address = server.address;
    let runtime = local_runtime(address);
    let cache = dual();
    let mut inputs = limiter_inputs(Arc::clone(&cache));
    inputs.ports.router = Some(Arc::new(ProductionSnapshot));
    let limiter = v3_limiter_with_runtime(inputs, runtime);
    limiter.hook.assembly.batch_limiter().unwrap();
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let stash = RequestStashSlot::default();
    limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await
        .unwrap();
    let request = server.finish().unwrap();
    assert_eq!(request.line, "GET /v1/files/file-1/content HTTP/1.1");
    assert!(request.head.contains(&format!("host: {address}\r\n")));
    assert!(
        request
            .head
            .contains("authorization: Bearer runtime-key\r\n")
    );
    assert!(
        request
            .head
            .contains("openai-organization: runtime-org\r\n")
    );
    assert_counter(&cache, "{api_key:key-1}:tokens", 10_i64);
}

#[tokio::test]
async fn batch_limiter_runtime_installs_batch_limiter() {
    assert_runtime_charge(batch_data()).await;
}

#[tokio::test]
async fn batch_limiter_empty_provider_uses_request_model() {
    let mut data = batch_data();
    data.insert("custom_llm_provider".to_owned(), Json::Text(String::new()));
    data.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    assert_runtime_charge(data).await;
}

#[tokio::test]
async fn batch_limiter_empty_provider_prefers_embedded_model() {
    let file = encode_file_id_with_model("file-1", "gpt-4o", RoutingIdType::File);
    let data = RequestData::from([
        ("custom_llm_provider".to_owned(), Json::Text(String::new())),
        ("model".to_owned(), Json::Text("unknown".to_owned())),
        ("input_file_id".to_owned(), Json::Text(file)),
    ]);
    assert_runtime_charge(data).await;
}

#[tokio::test]
async fn batch_limiter_empty_provider_rejects_resolved_batch_over_tpm() {
    let server = serve(reply("200 OK", &[], FILE), Duration::ZERO).unwrap();
    let cache = dual();
    let mut inputs = limiter_inputs(Arc::clone(&cache));
    inputs.ports.router = Some(Arc::new(ProductionSnapshot));
    let limiter = v3_limiter_with_runtime(inputs, local_runtime(server.address));
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":9}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    data.insert("custom_llm_provider".to_owned(), Json::Text(String::new()));
    data.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    let result = limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await;
    assert_eq!(
        server.finish().unwrap().line,
        "GET /v1/files/file-1/content HTTP/1.1"
    );
    let error = assert_batch_rejection(result);
    assert!(error.message.contains("batch tokens rate limit reached"));
    assert_eq!(cache.get_cache("{api_key:key-1}:tokens", true), None);
}

#[test]
fn batch_limiter_provider_file_runtime_reads_config_environment_and_settings() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "litellm_settings:\n  api_key: litellm-key\nenvironment_variables:\n  OPENAI_BASE_URL: https://config.example/v1\n  OPENAI_ORGANIZATION: config-org\n",
    )
    .unwrap();
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client_policy =
        Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&client_policy).unwrap();
    let runtime = ProviderFileRuntime::from_config(&config, client, Arc::clone(&policy));
    assert!(Arc::ptr_eq(&policy, &runtime.policy));
    assert_eq!(
        runtime
            .environment
            .get("OPENAI_BASE_URL")
            .map(String::as_str),
        Some("https://config.example/v1")
    );
    assert_eq!(
        runtime
            .environment
            .get("OPENAI_ORGANIZATION")
            .map(String::as_str),
        Some("config-org")
    );
    let api_key = runtime.settings.api_key.as_ref().unwrap();
    assert_eq!(api_key.expose_secret(), "litellm-key");
    let source = ProviderFileSource::new(runtime);
    let transport = source.transport.unwrap();
    assert!(Arc::ptr_eq(&policy, &transport.policy));
}
