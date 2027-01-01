#![cfg(test)]

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_core::api::file_content_stream::target::{
    ContentOperation, ContentReply, ContentTarget, FileContentDispatch, NewLogger,
};
use betterlite_core::api::file_routing_ids::{RoutingIdType, routing::encode_file_id_with_model};
use betterlite_core::api::model_credentials::trusted_snapshot;
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::stream::FileContentStreamingResult;
use betterlite_provider::api::file_provider_selection::FileProviderConfig;
use betterlite_provider::vertex_service_dispatch::download::Download;
use betterlite_provider::vertex_service_dispatch::files::{file_deployment, file_headers};
use futures_util::stream;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio::fs::read_to_string;
use tracing::instrument::WithSubscriber as _;

use super::support::{
    CLEARED_UPLOAD_FIELDS, FILES, NAMED_ACCOUNT_CONFIG, NAMED_UPLOAD_KEY, Scenario, UPLOAD_HEADERS,
    app, boot, call, named_upload, upstream,
};
use crate::api::file_content_route::open::{DispatchError, ProductionOpener, SilentLogging};
use crate::api::file_content_route::ports::{OpenCall, OpenedContent};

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
