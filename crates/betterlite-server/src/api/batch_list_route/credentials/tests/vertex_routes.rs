#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::file_content_stream::target::{
    ContentOperation, ContentReply, ContentTarget, FileContentDispatch, NewLogger,
};
use betterlite_core::api::file_routing_ids::{RoutingIdType, routing::encode_file_id_with_model};
use betterlite_core::api::model_credentials::{CredentialSource as _, trusted_snapshot};
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::stream::FileContentStreamingResult;
use betterlite_provider::api::file_provider_selection::FileProviderConfig;
use betterlite_provider::vertex_service_dispatch::download::Download;
use betterlite_provider::vertex_service_dispatch::files::{file_deployment, file_headers};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::{parts::RouterParts, router::ProxyRouter};
use futures_util::stream;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio::fs::read_to_string;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;
use tracing::instrument::WithSubscriber as _;

use super::super::RouteCatalog;
use crate::api::file_content_route::catalog::{ConfigCatalog, file_pins, vertex_fields};
use crate::api::file_content_route::open::{DispatchError, ProductionOpener, SilentLogging};
use crate::api::file_content_route::ports::{OpenCall, OpenedContent};
use crate::routes::tests::{ReplicaPair, executor_and_shared, router, state_over};
use crate::state::ServerState;

const FILES: &str = include_str!(
    "../../../../../../../tools/oracle/cases/api/vertex-services/native-file-lifecycle.yaml"
);
pub(super) const BATCHES: &str = include_str!(
    "../../../../../../../tools/oracle/cases/api/vertex-services/native-batch-lifecycle.yaml"
);
const DISCOVERY: &str = include_str!(
    "../../../../../../../tools/oracle/cases/api/vertex-services/discovery-search.yaml"
);
const RAG: &str =
    include_str!("../../../../../../../tools/oracle/cases/api/vertex-services/rag-vector.yaml");

#[derive(Deserialize)]
struct Scenario {
    config: String,
    env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Deployments {
    model_list: Vec<ModelEntry>,
}

pub(super) fn app(source: &str, address: &str) -> Router {
    let (case, _) = parse_view::<Scenario>(&source.replace("{{upstream}}", address)).unwrap();
    router(boot(&case), Router::new(), Router::new())
}

fn boot(case: &Scenario) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: case.env.clone(),
    }
    .load(&case.config)
    .unwrap();
    let (executor, mut shared) = executor_and_shared(&config, case.env.clone(), None);
    let policy = ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, &case.env).unwrap();
    shared.client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    if !config.model_list.is_empty() {
        let shared = &state.shared;
        let construction =
            RouterConstruction::read(&shared.live_secrets.lookup, &shared.environment);
        let mut parts = RouterParts::from_config(&config, false, construction);
        let (deployments, _) = parse_view::<Deployments>(&case.config).unwrap();
        parts.entries = deployments.model_list;
        assert!(
            state
                .shared
                .router
                .install(ProxyRouter::build(parts).unwrap())
        );
    }
    state
}

pub(super) async fn call(gateway: Router, request: Request<Body>, status: StatusCode) -> String {
    let response = gateway.oneshot(request).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(parts.status, status, "{body}");
    body
}

pub(super) async fn upstream(server: Serving) -> Captured {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

#[tokio::test]
async fn provider_metadata_uses_selected_key() {
    let response = r#"{"id":"f","object":"file","bytes":3,"created_at":1,"filename":"a.txt","purpose":"assistants"}"#;
    let upstream_server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let source = "
config: |
  general_settings: {master_key: oracle-master}
  model_list:
    - model_name: team-model
      litellm_params: {model: openai/gpt-4o, api_base: '{{upstream}}/v1', api_key: sk-team-file}
env: {OPENAI_API_KEY: sk-global-file}
";
    let request = Request::get("/openai/v1/files/f")
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let gateway = app(source, &format!("http://{}", upstream_server.address));
    call(gateway, request, StatusCode::OK).await;
    let captured = upstream(upstream_server).await;
    assert!(captured.head.contains("Bearer sk-team-file"));
}

const DEPLOYMENTS: &str = r#"
general_settings: {master_key: sk-test}
model_list:
  - model_name: north
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://same.example", vertex_credentials: n.json, gcs_bucket_name: alpha}
    model_info: {id: first, supported_environments: [development]}
  - model_name: south
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://same.example", vertex_credentials: s.json, gcs_bucket_name: beta}
    model_info: {id: second}
"#;

fn filtered_deployments() -> Arc<ServerState> {
    let case = Scenario {
        config: DEPLOYMENTS.to_owned(),
        env: BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]),
    };
    boot(&case)
}

#[tokio::test]
async fn batch_catalog_resolves_the_selected_account_and_bucket() {
    let server = filtered_deployments();
    let list = RouteCatalog { server: &server };
    let fields = list
        .credentials_with_provider("south", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        fields["vertex_credentials"],
        Json::Text("s.json".to_owned())
    );
    assert_eq!(fields["gcs_bucket_name"], Json::Text("beta".to_owned()));
}

#[tokio::test]
async fn file_catalog_pins_the_active_deployment_privately() {
    let server = filtered_deployments();
    let files = ConfigCatalog {
        router: server.shared.router.get().unwrap(),
    };
    let selected = files
        .credentials_with_provider("second", None)
        .unwrap()
        .unwrap();
    assert_eq!(files.router.catalog_snapshot().models.len(), 1);
    assert_eq!(selected[SLOT], Json::Text("second".to_owned()));
    let private = vertex_fields(&server.shared, "second").unwrap();
    assert_eq!(
        private["vertex_credentials"],
        Json::Text("s.json".to_owned())
    );
    assert_eq!(private["gcs_bucket_name"], Json::Text("beta".to_owned()));
    assert!(vertex_fields(&server.shared, "first").is_err());
    assert!(vertex_fields(&server.shared, "south").is_err());
    assert!(!selected.contains_key("vertex_credentials"));
    assert!(
        files
            .credentials_with_provider("missing", None)
            .unwrap()
            .is_none()
    );
}

const NAMED_ACCOUNT_CONFIG: &str = "
general_settings: {master_key: sk-test}
credential_list:
  - credential_name: account
    credential_info: {}
    credential_values:
      vertex_credentials: {project_id: team}
      vertex_ai_credentials: {project_id: alias}
      extra_headers: null
      custom_endpoint: LEGACY_FLAG
      gcs_bucket_name: shared
      allow_legacy_cloud_file_ids: LEGACY_FLAG
model_list:
  - model_name: south
    litellm_params: {model: vertex_ai/gemini-2.5-flash, litellm_credential_name: account, vertex_credentials: inline.json, gcs_bucket_name: beta}
    model_info: {id: south-id}
";

#[rstest]
#[case::wildcard(Some("gemini-2.5-flash-lite"), true)]
#[case::provider(None, false)]
#[tokio::test]
async fn named_account_overrides_inline(#[case] model: Option<&str>, #[case] legacy: bool) {
    let flag = if legacy { "true" } else { "false" };
    let server = boot(&Scenario {
        config: NAMED_ACCOUNT_CONFIG.replace("LEGACY_FLAG", flag),
        env: BTreeMap::new(),
    });
    let mut fields = JsonObject::new();
    fields.insert(SLOT.to_owned(), Json::Text("south-id".to_owned()));
    if let Some(name) = model {
        fields.insert("model".to_owned(), Json::Text(name.to_owned()));
    }
    let mut pins = trusted_snapshot(&fields);
    file_pins(&server.shared, &mut pins).unwrap();
    let values = &pins.values;
    assert_eq!(
        values["vertex_credentials"].expose_secret(),
        r#"{"project_id": "team"}"#
    );
    assert_eq!(
        values["vertex_ai_credentials"].expose_secret(),
        r#"{"project_id": "alias"}"#
    );
    assert_eq!(values["gcs_bucket_name"].expose_secret(), "shared");
    assert_eq!(values["allow_legacy_cloud_file_ids"].expose_secret(), flag);
    assert_eq!(values["custom_endpoint"].expose_secret(), flag);
    assert_eq!(values["extra_headers"].expose_secret(), "{}");
    assert_eq!(
        pins.values.get("model").map(|name| name.expose_secret()),
        model
    );
}

#[rstest]
#[case::allowed(true, StatusCode::OK)]
#[case::denied(false, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn encoded_legacy_content_uses_named_flag(#[case] legacy: bool, #[case] status: StatusCode) {
    let source = format!(
        "
config: |
  general_settings: {{master_key: oracle-master}}
  credential_list:
    - credential_name: account
      credential_info: {{}}
      credential_values: {{allow_legacy_cloud_file_ids: {legacy}}}
  model_list:
    - model_name: north
      litellm_params: {{model: vertex_ai/gemini-2.5-flash, litellm_credential_name: account, gcs_bucket_name: docs}}
      model_info: {{id: north-id}}
env: {{GCS_MOCK: 'true', GCS_MOCK_LATENCY_MS: '0'}}
"
    );
    let id = encode_file_id_with_model("gs://docs/legacy.jsonl", "north", RoutingIdType::File);
    let request = Request::get(format!("/v1/files/{id}/content"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    call(app(&source, ""), request, status).await;
}

fn explicit_vertex() -> String {
    FILES.replace(
        "model: vertex_ai/gemini-2.5-flash",
        "model: gemini-2.5-flash\n        custom_llm_provider: vertex_ai",
    )
}

fn inactive_first() -> String {
    FILES
        .replace("env: {}", "env: {LITELLM_ENVIRONMENT: production}")
        .replace("    - model_name: north", "    - model_name: dev
      model_info: {id: inactive, supported_environments: [development]}
      litellm_params: {model: vertex_ai/gemini-2.5-flash, vertex_credentials: dev.json, gcs_bucket_name: dev}
    - model_name: north")
}

#[rstest]
#[case::read(FILES, Method::GET, "other", "")]
#[case::delete(FILES, Method::DELETE, "other", "")]
#[case::contents(FILES, Method::GET, "other", "/content")]
#[case::explicit_provider(&explicit_vertex(), Method::GET, "other", "")]
#[case::inactive_first_deployment(&inactive_first(), Method::DELETE, "dev", "")]
#[tokio::test]
async fn rejects_another_bucket_before_opening_gcs(
    #[case] source: &str,
    #[case] method: Method,
    #[case] bucket: &str,
    #[case] suffix: &str,
) {
    let gateway = app(source, "http://127.0.0.1:1");
    let request = Request::builder()
        .method(method)
        .uri(format!(
            "/v1/files/gs://{bucket}/litellm-vertex-files/f{suffix}?model=north"
        ))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let body = call(gateway, request, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(
        body.contains("file_id bucket does not match the configured storage bucket"),
        "{body}"
    );
}

#[rstest]
#[case::inline(FILES.to_owned(), Some("north"), "gemini-2.5-flash", true)]
#[case::named(
    named_upload(NAMED_UPLOAD_KEY),
    Some("north"),
    "gemini-2.5-flash",
    false
)]
#[case::wildcard(
    wildcard_upload(),
    Some("north/gemini-2.5-flash-lite"),
    "gemini-2.5-flash-lite",
    false
)]
#[case::provider(named_upload(NAMED_UPLOAD_KEY), None, "gemini-2.5-pro", false)]
#[tokio::test]
async fn gateway_posts_converted_jsonl_to_the_selected_bucket(
    #[case] scenario: String,
    #[case] route_model: Option<&str>,
    #[case] object_model: &str,
    #[case] minted: bool,
) {
    let metadata = r#"{"id":"docs/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;
    let server = serve(reply("200 OK", &[], metadata), Duration::ZERO).unwrap();
    let gateway = app(&scenario, &format!("http://{}", server.address));
    let body = call(
        gateway,
        upload_request(route_model, UPLOAD_ROW),
        StatusCode::OK,
    )
    .await;
    assert!(body.contains("uploaded"), "{body}");
    let captured = upstream(server).await;
    assert!(
        captured
            .line
            .starts_with("POST /upload/storage/v1/b/docs/o?")
    );
    assert!(
        captured
            .line
            .contains(&format!("models%2F{object_model}%2F"))
    );
    assert!(captured.body.contains("contents"));
    assert!(captured.body.contains("Explain"));
    assert_eq!(captured.head.contains("Bearer "), minted);
}

pub(super) const UPLOAD_ROW: &str = r#"{"custom_id":"x","method":"POST","url":"/v1/responses","body":{"model":"gemini-2.5-pro","input":"Explain"}}"#;

pub(super) fn upload_request(model: Option<&str>, input: &str) -> Request<Body> {
    let parts: Vec<_> = [("purpose", "batch"), ("file", input)]
        .into_iter()
        .chain(model.map(|name| ("model", name)))
        .map(|(name, data)| MultipartPart {
            name: name.to_owned(),
            data: data.as_bytes().to_vec(),
            file_name: (name == "file").then(|| "input.jsonl".to_owned()),
            content_type: (name == "file").then(|| "application/jsonl".to_owned()),
        })
        .collect();
    Request::post("/vertex_ai/v1/files")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "multipart/form-data; boundary=example")
        .body(Body::from(encode("example", &parts).unwrap()))
        .unwrap()
}

fn wildcard_upload() -> String {
    named_upload(NAMED_UPLOAD_KEY)
        .replace("model_name: north", "model_name: 'north/*'")
        .replace("model: vertex_ai/gemini-2.5-flash", "model: 'vertex_ai/*'")
}

const NAMED_UPLOAD_KEY: &str = "api_key: named-key, vertex_credentials: absent.json";
const CLEARED_UPLOAD_FIELDS: &str =
    "api_key: null, gcs_bucket_name: null, bucket_name: selected-docs";

fn named_upload(fields: &str) -> String {
    let account = format!(
        "  credential_list:
    - credential_name: account
      credential_info: {{}}
      credential_values: {{api_base: \"{upstream}\", {fields}}}
  model_list:",
        upstream = "{{upstream}}",
    );
    FILES
        .replace(
            r#"api_base: "{{upstream}}""#,
            "api_base: http://127.0.0.1:1\n        litellm_credential_name: account\n        api_key: inline-key",
        )
        .replace("  model_list:", &account)
}

const UPLOAD_HEADERS: &str = "extra_headers: {Authorization: 'Bearer configured-header'}";

struct InspectDownload;

impl FileContentDispatch for InspectDownload {
    type Client = Download;
    type Config = FileProviderConfig;
    type Logging = SilentLogging;
    type Error = DispatchError;

    fn files_config(&self, provider: ProviderId) -> Option<FileProviderConfig> {
        assert_eq!(provider, ProviderId::VertexAi);
        Some(FileProviderConfig::VertexAi)
    }

    fn create_logging(&self, _seed: &NewLogger) -> Arc<SilentLogging> {
        Arc::new(SilentLogging)
    }

    async fn content(
        &self,
        target: ContentTarget<'_, Self::Config, Self::Client>,
        operation: ContentOperation<'_>,
    ) -> Result<ContentReply, DispatchError> {
        let ContentTarget::Generic(content) = target else {
            panic!("expected Vertex content");
        };
        let ContentOperation::Streamed {
            request,
            chunk_size,
        } = operation
        else {
            panic!("expected a streaming request");
        };
        assert!(!format!("{request:?}").contains("configured-header"));
        let client = content.client.unwrap().transport;
        let entry =
            file_deployment(&client.config, &client.environment, content.trusted, None).unwrap();
        let headers = file_headers(
            &entry,
            &content.headers,
            content.params.api_key.as_ref(),
            client.credentials.as_ref(),
        )
        .await
        .unwrap();
        assert!(headers["authorization"].is_sensitive());
        assert_eq!(headers["authorization"], "Bearer configured-header");
        let reply = FileContentStreamingResult::new(
            Box::pin(stream::empty()),
            &HeaderMap::new(),
            chunk_size,
        );
        Ok(ContentReply::Streamed(Box::new(reply)))
    }
}

#[tokio::test]
async fn named_authorization_stays_out_of_content_request_debug() {
    let config = NAMED_ACCOUNT_CONFIG
        .replace("LEGACY_FLAG", "false")
        .replace("extra_headers: null", UPLOAD_HEADERS)
        .replace(
            "vertex_credentials: {project_id: team}",
            "api_key: named-key",
        );
    let state = boot(&Scenario {
        config,
        env: BTreeMap::new(),
    });
    let pins = JsonObject::from([(SLOT.to_owned(), Json::Text("south-id".to_owned()))]);
    let call = OpenCall {
        file_id: "gs://shared/litellm-vertex-files/f".to_owned(),
        provider: "vertex_ai".to_owned(),
        data: JsonObject::new(),
        stream: true,
        trusted: Some(trusted_snapshot(&pins)),
    };
    let opener = ProductionOpener::new(&state);
    let result = opener.open_with(call, InspectDownload).await.unwrap();
    assert!(matches!(result, OpenedContent::Streamed(_)));
}

#[rstest]
#[case::cleared(named_upload(CLEARED_UPLOAD_FIELDS), "selected-docs", "Bearer ")]
#[case::headers(
    named_upload(&format!("{NAMED_UPLOAD_KEY}, {UPLOAD_HEADERS}")),
    "docs",
    "Bearer configured-header"
)]
#[tokio::test]
async fn upload_uses_named_storage_and_authorization(
    #[case] scenario: String,
    #[case] bucket: &str,
    #[case] authorization: &str,
) {
    let response = r#"{"id":"test/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;
    let server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let gateway = app(&scenario, &format!("http://{}", server.address));
    let input = UPLOAD_ROW.replace("gemini-2.5-pro", "north");
    let request = upload_request(Some("north"), &input);
    call(gateway, request, StatusCode::OK).await;
    let captured = upstream(server).await;
    assert!(
        captured
            .line
            .starts_with(&format!("POST /upload/storage/v1/b/{bucket}/o?"))
    );
    assert!(captured.head.contains(authorization));
}

#[rstest]
#[case::buffered(false)]
#[case::streamed(true)]
#[tokio::test]
async fn content_uses_the_named_bucket_after_clearing_inline_storage(#[case] stream: bool) {
    let source = named_upload(CLEARED_UPLOAD_FIELDS).replace(
        "env: {}",
        "env: {GCS_MOCK: 'true', GCS_MOCK_LATENCY_MS: '0'}",
    );
    let id = encode_file_id_with_model(
        "gs://selected-docs/litellm-vertex-files/f",
        "north",
        RoutingIdType::File,
    );
    let request = Request::get(format!("/v1/files/{id}/content?stream={stream}"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    call(app(&source, "http://127.0.0.1:1"), request, StatusCode::OK).await;
}

#[tokio::test]
async fn named_custom_endpoint_rejects_batch_upload() {
    let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", sink.local_addr().unwrap());
    let source = named_upload("api_key: named-key, custom_endpoint: true");
    let scenario = source.replace("env: {}", &format!("env: {{HTTPS_PROXY: '{address}'}}"));
    let row = r#"{"custom_id":"x","method":"POST","url":"/v1/chat/completions","body":{"model":"north","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"gs://docs/photo"}}]}]}}"#;
    let request = upload_request(Some("north"), row);
    let response = call(app(&scenario, &address), request, StatusCode::BAD_REQUEST).await;
    assert!(
        response.contains("batch prediction is not supported"),
        "{response}"
    );
    assert!(
        timeout(Duration::from_millis(50), sink.accept())
            .await
            .is_err()
    );
}

#[rstest]
#[case::headers("extra_headers", "'Bearer header-token-sentinel'")]
#[case::header_value("extra_headers", "{Authorization: [header-token-sentinel]}")]
#[case::bucket("gcs_bucket_name", "[header-token-sentinel]")]
#[case::alias("vertex_ai_credentials", "[header-token-sentinel]")]
#[case::custom_endpoint("custom_endpoint", "{name: header-token-sentinel}")]
#[tokio::test]
async fn malformed_named_file_settings_are_rejected_without_exposing_values(
    #[case] field: &str,
    #[case] value: &str,
) {
    let source = named_upload(&format!("{NAMED_UPLOAD_KEY}, {field}: {value}")).replace(
        "env: {}",
        "env: {GCS_BUCKET_NAME: docs, GCS_MOCK: 'true', GCS_MOCK_LATENCY_MS: '0'}",
    );
    let id = encode_file_id_with_model(
        "gs://docs/litellm-vertex-files/f",
        "north",
        RoutingIdType::File,
    );
    let request = Request::get(format!("/v1/files/{id}/content?stream=true"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let logs = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let message = async {
        call(
            app(&source, "http://127.0.0.1:1"),
            request,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await
    }
    .with_subscriber(subscriber)
    .await;
    let trace = read_to_string(logs.path()).await.unwrap();
    assert!(message.contains(field), "{message}");
    assert!(trace.contains(field), "{trace}");
    assert!(!message.contains("header-token-sentinel"));
    assert!(!trace.contains("header-token-sentinel"));
}

#[tokio::test]
async fn vertex_upload_preserves_upstream_rejection() {
    let response = r#"{"error":{"message":"bucket write quota exhausted","code":"quota"}}"#;
    let server = serve(
        reply(
            "429 Too Many Requests",
            &[("content-type", "application/json")],
            response,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let gateway = app(
        &named_upload(NAMED_UPLOAD_KEY),
        &format!("http://{}", server.address),
    );
    let body = call(
        gateway,
        upload_request(Some("north"), UPLOAD_ROW),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert!(body.contains("bucket write quota exhausted"), "{body}");
    assert!(
        upstream(server)
            .await
            .line
            .starts_with("POST /upload/storage/")
    );
}

#[rstest]
#[case::model("model", r#""next_page_token":"continue""#)]
#[case::target("target_model_names", r#""has_more":true"#)]
#[tokio::test]
async fn gateway_lists_vertex_jobs_with_model_credentials(
    #[case] selector: &str,
    #[case] expected: &str,
) {
    let output = r#"{"batchPredictionJobs":[],"nextPageToken":"continue"}"#;
    let server = serve(reply("200 OK", &[], output), Duration::ZERO).unwrap();
    let gateway = app(BATCHES, &format!("http://{}", server.address));
    let request = Request::get(format!("/v1/batches?{selector}=north&limit=2"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains(expected), "{body}");
    let captured = upstream(server).await;
    assert!(
        captured.line.contains("batchPredictionJobs?pageSize=2"),
        "{}",
        captured.line
    );
    assert!(captured.head.contains("Bearer "));
}

#[rstest]
#[case::rag(
    RAG,
    ":retrieveContexts",
    r#"{"contexts":{"contexts":[{"text":"answer","sourceUri":"gs://docs/a"}]}}"#
)]
#[case::discovery(
    DISCOVERY,
    ":search",
    r#"{"results":[{"chunk":{"id":"a","content":"answer"}}]}"#
)]
#[tokio::test]
async fn registry_selects_the_vertex_search_backend(
    #[case] source: &str,
    #[case] suffix: &str,
    #[case] result: &str,
) {
    check_search_backend(source, suffix, result).await;
}

async fn check_search_backend(source: &str, suffix: &str, result: &str) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let gateway = app(source, &format!("http://{}", server.address));
    let request = Request::post("/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"show notes"}"#))
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains("answer"), "{body}");
    let captured = upstream(server).await;
    assert!(captured.line.contains(suffix), "{}", captured.line);
    assert!(captured.head.contains("Bearer "));
    assert!(captured.body.contains("show notes"));
}

#[tokio::test]
async fn database_store_selects_its_vertex_account() {
    let result = r#"{"contexts":{"contexts":[{"text":"answer","sourceUri":"gs://docs/a"}]}}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let pair = ReplicaPair::open().await;
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            (
                "VERTEXAI_CREDENTIALS".to_owned(),
                "missing-default.json".to_owned(),
            ),
            ("VERTEXAI_PROJECT".to_owned(), "global-project".to_owned()),
            ("VERTEXAI_LOCATION".to_owned(), "us-central1".to_owned()),
        ]),
    }
    .load("general_settings: {master_key: oracle-master}\nmodel_list: []")
    .unwrap();
    let base = format!("http://{}/rag", server.address);
    seed_vertex_store(&pair, base).await;
    let state = state_over(&config, Some(pair.stores.clone()));
    let gateway = router(state, Router::new(), Router::new());
    let request = Request::post("/v1/vector_stores/db-docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"database corpus"}"#))
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    let captured = upstream(server).await;
    assert!(body.contains("answer"), "{body}");
    assert!(captured.line.contains("/rag:retrieveContexts"));
    assert!(
        captured
            .body
            .contains("projects/row-project/locations/us-east4/ragCorpora/db-docs")
    );
    assert!(captured.head.contains("Bearer "));
    pair.close().await;
}

async fn seed_vertex_store(pair: &ReplicaPair, base: String) {
    let (case, _) = parse_view::<Scenario>(DISCOVERY).unwrap();
    let fixture = ConfigLoader { lookup: case.env }
        .load(&case.config)
        .unwrap();
    let registration = fixture
        .sections
        .vector_store_registry
        .stores
        .first()
        .unwrap();
    let credentials = registration.litellm_params.as_ref().unwrap()["vertex_credentials"].clone();
    let fields = JsonObject::from([
        ("api_base".to_owned(), Json::Text(base)),
        (
            "vertex_ai_project".to_owned(),
            Json::Text("row-project".to_owned()),
        ),
        (
            "vertex_ai_location".to_owned(),
            Json::Text("us-east4".to_owned()),
        ),
        ("vertex_ai_credentials".to_owned(), credentials),
    ]);
    let params = serde_json::to_string(&fields).unwrap();
    pair.seed(&format!(
        r#"INSERT INTO "LiteLLM_ManagedVectorStoresTable"
           ("vector_store_id", "custom_llm_provider", "vector_store_name", "updated_at", "litellm_params")
           VALUES ('db-docs', 'vertex_ai', 'Database corpus', CURRENT_TIMESTAMP, $vertex${params}$vertex$::jsonb)"#
    ))
    .await;
}

#[rstest]
#[case::list("[]")]
#[case::text("''")]
#[tokio::test]
async fn empty_search_mock_reaches_vertex(#[case] mock: &str) {
    let source = DISCOVERY
        .replace(
            "  model_list: []",
            &format!(
                "  model_list: []\n  credential_list:\n    - credential_name: sample\n      credential_info: {{}}\n      credential_values: {{mock_response: {mock}}}"
            ),
        )
        .replace(
            "        vector_store_id: docs",
            "        vector_store_id: docs\n        litellm_credential_name: sample",
        );
    let result = r#"{"results":[{"chunk":{"id":"a","content":"answer"}}]}"#;
    check_search_backend(&source, ":search", result).await;
}

#[tokio::test]
async fn invalid_vertex_search_credentials_keep_the_error() {
    let source = "
config: |
  general_settings: {master_key: oracle-master}
  model_list: []
  vector_store_registry:
    - vector_store_name: docs
      litellm_params:
        vector_store_id: docs
        custom_llm_provider: vertex_ai
        vertex_credentials: {type: gdch_service_account}
env: {}
";
    let request = Request::post("/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"notes"}"#))
        .unwrap();
    let response = app(source, "").oneshot(request).await.unwrap();
    assert!(response.status().is_server_error());
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("have no Google auth SDK builder"), "{body}");
}

#[tokio::test]
async fn gateway_posts_the_rag_corpus_body() {
    let output = r#"{"name":"projects/oracle-project/locations/us-central1/ragCorpora/9","display_name":"notes"}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], output),
        Duration::ZERO,
    )
    .unwrap();
    let guarded = RAG
        .replace(
            "vector_store_id: docs",
            "vector_store_id: docs\n        vertex_credentials: {type: gdch_service_account}",
        )
        .replace(
            "credential_values: {api_base:",
            "credential_values: {mock_response: {}, api_base:",
        );
    let gateway = app(&guarded, &format!("http://{}", server.address));
    let input = r#"{"name":"notes","vector_store_id":"docs","custom_llm_provider":"vertex_ai","litellm_credential_name":"corpus","metadata":{"team":"readers"}}"#;
    let request = Request::post("/vector_stores")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(input))
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains("notes"), "{body}");
    let captured = upstream(server).await;
    assert!(captured.line.contains("/ragCorpora"));
    assert!(captured.body.contains("display_name"));
    assert!(captured.body.contains("readers"));
}

#[rstest]
#[case::text("sample", "sample query")]
#[case::list("[{text: custom mock}]", "custom mock")]
#[tokio::test]
async fn registered_mock_returns_without_vertex_authentication(
    #[case] mock: &str,
    #[case] expected: &str,
) {
    let source = format!(
        "
config: |
  general_settings: {{master_key: oracle-master}}
  model_list: []
  vector_store_registry:
    - vector_store_name: notes
      litellm_params: {{vector_store_id: docs, custom_llm_provider: vertex_ai/search_api, litellm_credential_name: sample}}
  credential_list:
    - credential_name: sample
      credential_info: {{}}
      credential_values: {{mock_response: {mock}}}
env: {{}}
"
    );
    let request = Request::post("/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"notes"}"#))
        .unwrap();
    let body = call(app(&source, ""), request, StatusCode::OK).await;
    assert!(body.contains(expected), "{body}");
}

#[tokio::test]
async fn create_mock_returns_without_vertex_authentication() {
    let source = "
config: |
  general_settings: {master_key: oracle-master}
  model_list: []
  credential_list:
    - credential_name: sample
      credential_info: {}
      credential_values: {mock_response: {id: test-corpus}}
env: {}
";
    let request = Request::post("/vector_stores")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"notes","custom_llm_provider":"vertex_ai","litellm_credential_name":"sample"}"#,
        ))
        .unwrap();
    let body = call(app(source, ""), request, StatusCode::OK).await;
    assert!(body.contains("test-corpus"), "{body}");
}

#[rstest]
#[case::create("/v1/vector_stores")]
#[case::search("/vector_stores/docs/search")]
#[case::update("/v1/vector_stores/docs")]
#[tokio::test]
async fn vector_store_rejects_vertex_fields(
    #[case] path: &str,
    #[values(
        "vertex_credentials",
        "vertex_ai_credentials",
        "vertex_project",
        "vertex_ai_project",
        "vertex_location",
        "vertex_ai_location"
    )]
    field: &str,
) {
    let input = format!(r#"{{"name":"notes","query":"notes","{field}":"caller-value"}}"#);
    let request = Request::post(path)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(input))
        .unwrap();
    let body = call(
        app(DISCOVERY, "http://127.0.0.1:1"),
        request,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body,
        format!(r#"{{"detail":"{field} is reserved for server configuration"}}"#)
    );
}

#[rstest]
#[case::filter(r#"{"filter":"visible","pageSize":8}"#, StatusCode::OK)]
#[case::target(r#"{"servingConfig":"other"}"#, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn discovery_checks_the_native_search_body(#[case] extra: &str, #[case] status: StatusCode) {
    let output = r#"{"results":[]}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], output),
        Duration::ZERO,
    )
    .unwrap();
    let gateway = app(DISCOVERY, &format!("http://{}", server.address));
    let input = format!(r#"{{"query":"notes","extra_body":{extra}}}"#);
    let request = Request::post("/v1/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(input))
        .unwrap();
    let body = call(gateway, request, status).await;
    if status == StatusCode::OK {
        let captured = upstream(server).await;
        assert!(captured.body.contains(r#""pageSize":8"#));
        assert!(captured.body.contains(r#""filter":"visible""#));
    } else {
        assert!(body.contains("servingConfig"), "{body}");
    }
}
