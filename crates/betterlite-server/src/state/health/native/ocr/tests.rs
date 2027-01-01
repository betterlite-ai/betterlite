#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::proxy_router::handle::chat_params;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_ocr::ocr_document::OcrDocument;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_server_management::health_cycle::ports::ProbeRequest;
use betterlite_server_management::health_probe_modes::calls::OcrCall;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::OcrProbeCall as _;
use rstest::rstest;
use secrecy::SecretString;
use uuid::Uuid;

use super::{Credentials, OcrProbe, credentials, deployment};
use crate::app::inference::router_completion::tests::install_router;
use crate::health_access_and_connections::credential_scope::CONFIG_CONNECTION_FIELDS;
use crate::health_access_and_connections::visibility::HealthRouter as _;
use crate::health_shared::results::HealthResultsCache;
use crate::routes::tests::{empty_config, executor_and_shared, state_for};
use crate::state::ServerState;
use crate::state::health::health_status;
use crate::state::health::native::probes;
use betterlite_router::deployment_identity::spec::DeploymentSpec;

fn textract_server(address: SocketAddr) -> Arc<ServerState> {
    let yaml = format!(
        "model_list:\n  - model_name: scan\n    litellm_params: {{model: aws_textract/detect-document-text, api_base: http://{address}/, aws_access_key_id: original-id, aws_secret_access_key: original-secret, aws_region_name: us-west-2}}\n    model_info: {{id: scan, mode: ocr}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let (mut executor, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    executor.next_id = Uuid::nil;
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    assert!(install_router(&state, false));
    state
}

fn rotate_catalog_credentials(state: &ServerState) {
    let live = state.shared.router.get().unwrap();
    let mut catalog = live.catalog.write().unwrap();
    let row = Arc::make_mut(&mut catalog).models.first_mut().unwrap();
    row.litellm_params.insert(
        "aws_access_key_id".to_owned(),
        Json::Text("rotated-id".to_owned()),
    );
}

#[tokio::test]
async fn textract_uses_credentials_selected_before_catalog_rotation() {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"DocumentMetadata":{"Pages":1},"Blocks":[]}"#,
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let state = textract_server(upstream.address);
    let (provider, source) = probes(&state);
    let mut health = health_status(&state, provider, Arc::new(HealthResultsCache::default()));
    source.refresh(&mut health).unwrap();
    let selected = health.deployments.as_ref().unwrap().first().unwrap();
    assert_eq!(
        selected.litellm_params.get(&Uuid::nil().to_string()),
        Some(&Json::Text("scan".to_owned()))
    );
    rotate_catalog_credentials(&state);
    health
        .cycle
        .provider
        .check(ProbeRequest {
            params: selected.litellm_params.clone(),
            mode: Some("ocr".to_owned()),
            prompt: "health check".to_owned(),
            input: vec!["health check".to_owned()],
        })
        .await
        .unwrap();
    let captured = upstream.finish().unwrap();
    assert!(captured.head.contains("Credential=original-id/"));
}

fn mistral_params(address: SocketAddr) -> JsonObject {
    JsonObject::from([
        (
            String::from("model"),
            Json::Text(String::from("mistral-ocr-latest")),
        ),
        (
            String::from("custom_llm_provider"),
            Json::Text(String::from("mistral")),
        ),
        (
            String::from("api_base"),
            Json::Text(format!("http://{address}")),
        ),
    ])
}

#[tokio::test]
async fn ocr_forwards_request_and_headers() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json"), ("x-ms-region","test-region"), ("x-ratelimit-remaining-requests","19")],
            r#"{"pages":[{"index":0,"markdown":"ready"}],"_hidden_params":{"headers":{"x-ms-region":"body-region","x-ratelimit-remaining-tokens":"27"}}}"#,
        ),
        Duration::ZERO,
    ).unwrap();
    let state = state_for(&empty_config());
    let probe = OcrProbe {
        server: Arc::downgrade(&state),
        credentials: None,
    };
    let result = probe
        .ocr(OcrCall {
            parameters: mistral_params(upstream.address),
            document: OcrDocument::DocumentUrl {
                document_url: String::from("data:application/pdf;base64,JVBERi0xLjQ="),
                extra: BTreeMap::new(),
            },
            api_key: Some(SecretString::from("fixture-key")),
            logging: None,
        })
        .await;
    let request = upstream.finish().unwrap();
    assert_eq!(request.line, "POST /v1/ocr HTTP/1.1");
    assert!(request.body.contains("JVBERi0xLjQ="));
    let headers = result.unwrap().hidden_headers;
    assert_eq!(headers["x-ms-region"], "test-region");
    assert_eq!(headers["x-ratelimit-remaining-requests"], "19");
    assert_eq!(headers["x-ratelimit-remaining-tokens"], "27");
}

#[tokio::test]
async fn ocr_rejects_a_nonnumeric_timeout_before_dispatch() {
    let state = state_for(&empty_config());
    let probe = OcrProbe {
        server: Arc::downgrade(&state),
        credentials: None,
    };
    let call = OcrCall {
        parameters: JsonObject::from([
            (
                String::from("model"),
                Json::Text(String::from("mistral-ocr-latest")),
            ),
            (String::from("timeout"), Json::Text(String::from("invalid"))),
        ]),
        document: OcrDocument::DocumentUrl {
            document_url: String::from("data:application/pdf;base64,JVBERi0xLjQ="),
            extra: BTreeMap::new(),
        },
        api_key: None,
        logging: None,
    };
    let error = probe.ocr(call).await.unwrap_err();
    assert!(matches!(error, HealthProbeError::ParameterValue { key, .. } if key == "timeout"));
}

#[rstest]
#[case::model("model")]
#[case::provider("custom_llm_provider")]
#[case::destination("api_base")]
#[case::token("azure_ad_token")]
#[tokio::test]
async fn ocr_only_binds_an_unchanged_generated_deployment(#[case] name: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: scan\n    litellm_params: {model: azure_ai/mistral-ocr-2505, api_base: https://scan.example, azure_ad_token: original}\n")
    .unwrap();
    let state = state_for(&config);
    let params = chat_params(&config, 0).unwrap();
    let ids = generated_ids(&config);
    let id = ids[0].as_deref().unwrap();
    assert_eq!(deployment(&state, id, &params), Some(0));
    assert_eq!(deployment(&state, "unknown", &params), None);
    let mut overridden = params;
    overridden.insert(name.to_owned(), Json::Text(String::from("other")));
    assert_eq!(deployment(&state, id, &overridden), None);
}

fn install_trusted_scan(state: &Arc<ServerState>) -> JsonObject {
    let trusted = JsonObject::from([
        (
            "model".to_owned(),
            Json::Text("aws_textract/detect-document-text".to_owned()),
        ),
        (
            "aws_secret_access_key".to_owned(),
            Json::Text("configured".to_owned()),
        ),
    ]);
    assert!(install_router(state, false));
    let live = state.shared.router.get().unwrap();
    let mut catalog = live.catalog.write().unwrap();
    Arc::make_mut(&mut catalog).push(DeploymentSpec {
        model_name: "scan".to_owned(),
        litellm_params: trusted.clone(),
        model_info: JsonObject::from([("id".to_owned(), Json::Text("trusted".to_owned()))]),
        extra: JsonObject::new(),
    });
    trusted
}

#[rstest]
#[case::endpoint("api_base")]
#[case::secret("aws_secret_access_key")]
#[case::token("aws_session_token")]
#[case::model("model")]
#[tokio::test]
async fn textract_never_borrows_a_live_signer_after_an_override(#[case] name: &str) {
    let state = state_for(&empty_config());
    let trusted = install_trusted_scan(&state);
    let (_, source) = probes(&state);
    let mut selected = source.get_deployment("trusted").unwrap().unwrap();
    selected
        .litellm_params
        .retain(|field, _| !CONFIG_CONNECTION_FIELDS.contains(&field.as_str()));
    assert_eq!(
        selected.litellm_params[&source.identity_field],
        Json::Text("trusted".to_owned())
    );
    assert!(!format!("{selected:?}").contains("configured"));
    assert!(matches!(
        credentials(&state, None, "trusted", &trusted).unwrap(),
        Some(Credentials::Textract(_))
    ));
    let mut params = trusted;
    params.insert(name.to_owned(), Json::Text("other".to_owned()));
    assert!(
        credentials(&state, None, "trusted", &params)
            .unwrap()
            .is_none()
    );
}
