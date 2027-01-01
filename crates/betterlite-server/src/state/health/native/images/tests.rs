#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::health_probe_modes::calls::ProbeCall;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::ImageGenerationProbeCall as _;
use secrecy::SecretString;

use super::SdkProbes;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn generation_sends_the_health_prompt_to_the_provider() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"created":1,"data":[{"url":"https://example.test/health.png"}]}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let server = state_for(&empty_config());
    let parameters = JsonObject::from([
        ("model".to_owned(), Json::Text("openai/dall-e-3".to_owned())),
        (
            "api_base".to_owned(),
            Json::Text(format!("http://{}/v1", upstream.address)),
        ),
        ("prompt".to_owned(), Json::Text("health prompt".to_owned())),
    ]);
    SdkProbes(Arc::downgrade(&server))
        .generate(ProbeCall {
            parameters,
            api_key: Some(SecretString::from("fixture-key")),
            logging: None,
        })
        .await
        .unwrap();
    let request = upstream.finish().unwrap();
    assert_eq!(request.line, "POST /v1/images/generations HTTP/1.1");
    assert!(request.body.contains("health prompt"));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer fixture-key")
    );
    assert!(!request.body.contains("fixture-key"));
    assert!(!request.body.contains("api_base"));
}

#[tokio::test]
async fn generation_requires_a_prompt_before_selecting_a_provider() {
    let server = state_for(&empty_config());
    let result = SdkProbes(Arc::downgrade(&server))
        .generate(ProbeCall {
            parameters: JsonObject::new(),
            api_key: None,
            logging: None,
        })
        .await;
    assert!(
        matches!(result, Err(HealthProbeError::Backend {message, ..}) if message == "the prompt value must be text")
    );
}
