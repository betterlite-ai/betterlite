#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_server_management::health_probe_modes::calls::ProbeCall;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::BatchProbeCall as _;
use rstest::rstest;
use secrecy::SecretString;

use super::SdkProbes;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{CatalogDatabase, empty_config, state_for};

#[rstest]
#[case::healthy("200 OK", r#"{"object":"list","data":[],"has_more":false}"#, None)]
#[case::unauthorized("401 Unauthorized", r#"{"error":{"message":"bad key"}}"#, Some(401))]
#[tokio::test]
async fn batch_probe_contacts_the_provider(
    #[case] status: &str,
    #[case] payload: &str,
    #[case] error_status: Option<u16>,
) {
    let upstream = serve(
        reply(status, &[("content-type", "application/json")], payload),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: batches\n    litellm_params:\n      model: openai/gpt-4o-mini\nlitellm_settings:\n  require_managed_files: true\n")
    .unwrap();
    let database = CatalogDatabase::open(2).await;
    let server = database.state(&config);
    *server.managed_batch_store.lock().unwrap() = Some(server.shared.db.clone());
    assert!(install_router(&server, false));
    let response = SdkProbes(Arc::downgrade(&server))
        .list_batches(ProbeCall {
            parameters: JsonObject::from([
                (
                    "custom_llm_provider".to_owned(),
                    Json::Text("openai".to_owned()),
                ),
                (
                    "model".to_owned(),
                    Json::Text("openai/gpt-4o-mini".to_owned()),
                ),
                (
                    "api_base".to_owned(),
                    Json::Text(format!("http://{}/v1", upstream.address)),
                ),
                ("after".to_owned(), Json::Text("batch_before".to_owned())),
            ]),
            api_key: Some(SecretString::from("fixture-key")),
            logging: None,
        })
        .await;
    let request = upstream.finish().unwrap();
    assert_eq!(request.line, "GET /v1/batches?after=batch_before HTTP/1.1");
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer fixture-key")
    );
    match (response, error_status) {
        (Ok(answer), None) => assert!(answer.hidden_headers.is_empty()),
        (Err(HealthProbeError::Backend { class, .. }), Some(expected)) => {
            assert_eq!(class_status(&class), Some(expected));
        }
        (actual, expected) => panic!("unexpected batch result {actual:?} for {expected:?}"),
    }
    drop(server);
    database.close().await;
}

#[tokio::test]
async fn azure_batch_probe_reports_the_transport_limitation() {
    let server = state_for(&empty_config());
    assert!(install_router(&server, false));
    let failure = SdkProbes(Arc::downgrade(&server))
        .list_batches(ProbeCall {
            parameters: JsonObject::from([(
                "custom_llm_provider".to_owned(),
                Json::Text("azure".to_owned()),
            )]),
            api_key: None,
            logging: None,
        })
        .await
        .unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("batch listing provider azure is unavailable")
    );
}

#[tokio::test]
async fn batch_probe_preserves_provider_options_without_a_router() {
    use crate::api::batch_list_route::list_provider;
    use betterlite_core::api::batch_provider_list::BatchListTimeoutValue;
    let call = ProbeCall {
        parameters: serde_json::from_str(
            r#"{
            "custom_llm_provider":"openai","model":"test","timeout":"bad",
            "request_timeout":12,"max_retries":0,"limit":5,"organization":"test-org",
            "vertex_credentials":{"client_email":"test@example.com"}
        }"#,
        )
        .unwrap(),
        api_key: None,
        logging: None,
    };
    let request = super::provider_request(call).unwrap();
    assert!(
        matches!(request.timeout, Some(BatchListTimeoutValue::Text(ref value)) if value == "bad")
    );
    assert_eq!(request.request_timeout, Some(12.0_f64));
    assert_eq!(request.max_retries, Some(0));
    assert_eq!(request.limit, Some(5));
    assert_eq!(request.organization.as_deref(), Some("test-org"));
    assert!(request.vertex_credentials.is_some());
    assert!(request.alist_batches);
    let server = state_for(&empty_config());
    let result = list_provider(&server, request).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("timeout is not a number")
    );
}
