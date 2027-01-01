#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_ocr::ocr_document::OcrDocument;
use betterlite_server_management::health_probe_modes::calls::OcrCall;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::OcrProbeCall as _;
use secrecy::SecretString;

use super::OcrProbe;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn ocr_forwards_request_and_headers() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"pages":[{"index":0,"markdown":"ready"}],"_hidden_params":{"headers":{"x-ms-region":"test-region"}}}"#,
        ),
        Duration::ZERO,
    ).unwrap();
    let state = state_for(&empty_config());
    let probe = OcrProbe(Arc::downgrade(&state));
    let fields = JsonObject::from([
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
            Json::Text(format!("http://{}", upstream.address)),
        ),
    ]);
    let result = probe
        .ocr(OcrCall {
            parameters: fields,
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
    assert_eq!(
        result
            .unwrap()
            .hidden_headers
            .get("x-ms-region")
            .map(String::as_str),
        Some("test-region")
    );
}

#[tokio::test]
async fn ocr_rejects_a_nonnumeric_timeout_before_dispatch() {
    let state = state_for(&empty_config());
    let probe = OcrProbe(Arc::downgrade(&state));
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
