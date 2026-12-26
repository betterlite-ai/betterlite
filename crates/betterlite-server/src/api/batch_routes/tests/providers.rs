use super::super::provider::bedrock::{Control, credential_args};
use super::super::provider::{Cancellation, timeout};
use super::{BATCH, config, seen_lines, state_for, upstream};
use crate::api::batch_create_route::provider::ProviderBatchCall;
use axum::http::StatusCode;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::batch_call::transport::{
    ClientConfig, ControlPlaneFactory as _, ControlPlaneRequest, ControlPlaneTransport as _,
};
use betterlite_core::api::resource_sdk_settings::timeout::{FineTuningTimeout, StructuredTimeout};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::sdk::{Timeout, TimeoutPhases};
use rstest::rstest;
use secrecy::SecretString;
use std::time::Duration;

#[tokio::test]
async fn router_provider_errors() {
    let service = Cancellation::new(&state_for(&config("")));
    let empty = JsonObject::new();
    let missing = service.call_provider(&empty, "openai").await.unwrap_err();
    assert_eq!(Cancellation::failure_status(&missing), 400);
    let params = serde_json::from_str(r#"{"batch_id":"batch_a","timeout":"oops"}"#).unwrap();
    let invalid = service.call_provider(&params, "openai").await.unwrap_err();
    assert_eq!(Cancellation::failure_status(&invalid), 500);
    let wrong = serde_json::from_str(r#"{"api_key":false}"#).unwrap();
    let bad_input = service
        .execute(&wrong, "openai", "batch_a", None)
        .await
        .unwrap_err();
    assert_eq!(bad_input.status(), Some(400));
}

#[test]
fn phased_timeout() {
    let phases = StructuredTimeout {
        connect: Some(1.0_f64),
        read: Some(2.0_f64),
        write: Some(3.0_f64),
        pool: None,
    };
    let mapped = timeout(&FineTuningTimeout::Structured(phases));
    assert_eq!(
        mapped,
        Timeout::Phases(TimeoutPhases {
            connect: Some(1.0_f64),
            read: Some(2.0_f64),
            write: Some(3.0_f64),
            pool: None
        })
    );
    assert_eq!(mapped.duration().unwrap(), Duration::from_secs(2));
    assert_eq!(
        timeout(&FineTuningTimeout::Seconds(4.0_f64))
            .duration()
            .unwrap(),
        Duration::from_secs(4)
    );
}

#[rstest]
#[case::v1("v1", "Bearer sk-azure", "/openai/v1/batches/batch_a/cancel")]
#[case::token("2024-10-21", "Bearer ad-token", "/openai/batches/batch_a/cancel")]
#[tokio::test]
async fn azure_authorization(#[case] version: &str, #[case] auth: &str, #[case] path: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let host = base.strip_suffix("/v1").unwrap();
    let fields = format!(
        r#"{{"api_base":"{host}","api_key":"sk-azure","api_version":"{version}","azure_ad_token":"ad-token"}}"#
    );
    let service = Cancellation::new(&state_for(&config("")));
    let data = serde_json::from_str(&fields).unwrap();
    let answer = service
        .execute(&data, "azure", "batch_a", None)
        .await
        .unwrap();
    assert_eq!(answer.id, "batch_a");
    assert_eq!(seen_lines(&seen), [format!("POST {path} {auth}")]);
}

#[tokio::test]
async fn azure_failures() {
    let (base, seen, _tasks) = upstream(StatusCode::CONFLICT, "already done").await;
    let service = Cancellation::new(&state_for(&config("")));
    let data =
        serde_json::from_str(&format!(r#"{{"api_base":"{base}","api_key":"sk-azure"}}"#)).unwrap();
    let error = service
        .execute(&data, "azure", "batch_a", None)
        .await
        .unwrap_err();
    assert_eq!(error.status(), Some(409));
    assert_eq!(error.to_string(), "already done");
    let missing = service
        .execute(&JsonObject::new(), "azure", "batch_a", None)
        .await
        .unwrap_err();
    assert_eq!(missing.status(), Some(400));
    assert_eq!(seen_lines(&seen).len(), 1);
}

#[tokio::test]
async fn vertex_invalid_credentials() {
    let service = Cancellation::new(&state_for(&config("")));
    let data =
        serde_json::from_str(r#"{"vertex_credentials":"{\"type\":\"gdch_service_account\"}"}"#)
            .unwrap();
    let error = service
        .execute(&data, "vertex_ai", "batch_a", None)
        .await
        .unwrap_err();
    assert_eq!(error.status(), Some(400));
    assert!(error.to_string().contains("gdch_service_account"));
}

#[tokio::test]
async fn bedrock_params() {
    let source = r#"{"aws_access_key_id":"id","aws_secret_access_key":"key","aws_session_token":"token","aws_region_name":"not/a/region"}"#;
    let params = serde_json::from_str(source).unwrap();
    let credentials = credential_args(&params).unwrap();
    assert_eq!(credentials.len(), 3);
    assert_eq!(
        credentials.get("aws_access_key_id").unwrap().get(),
        r#""id""#
    );
    assert_eq!(
        credentials.get("aws_secret_access_key").unwrap().get(),
        r#""key""#
    );
    assert_eq!(
        credentials.get("aws_session_token").unwrap().get(),
        r#""token""#
    );
    let service = Cancellation::new(&state_for(&config("")));
    let data = serde_json::from_str(source).unwrap();
    let error = service
        .execute(&data, "bedrock", "batch_a", None)
        .await
        .unwrap_err();
    assert_eq!(error.status(), None);
    assert!(error.to_string().contains("region"));
}

#[tokio::test]
async fn bedrock_control_request() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, "{}").await;
    let server = state_for(&config(""));
    let control = Control {
        client: server.shared.client.clone(),
        deadline: Duration::from_secs(5),
    };
    let credentials = Credentials {
        access_key_id: SecretString::from("a"),
        secret_access_key: SecretString::from("b"),
        session_token: None,
    };
    let client = control.client(ClientConfig {
        service_name: "bedrock",
        region: "us-east-1",
        credentials: &credentials,
        signature_version: "v4",
    });
    let request = ControlPlaneRequest {
        method: String::from("POST"),
        url: format!("{base}/job/stop"),
        headers: vec![(String::from("Authorization"), String::from("signed"))],
        body: Vec::new(),
    };
    let response = client.send(request).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"{}");
    assert_eq!(seen_lines(&seen), ["POST /v1/job/stop signed"]);
}
