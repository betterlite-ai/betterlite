use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use rstest::rstest;
use secrecy::SecretString;

use super::support::{WireError, authorized, request, state_yaml};
use crate::auth::auth_errors::FailureContext;
use crate::auth::auth_identity::StageFailure;
use crate::virtual_key_auth::pipeline::FailureDecoder;

#[derive(Clone, Default)]
struct DecoderInputs(Arc<Mutex<Vec<Option<usize>>>>);

// ResolvedKey hooks read the builder's fields even if the failure context decodes the original bytes again.
fn observe_input(request: &Request<Body>, body: Option<&Bytes>) -> FailureContext {
    let inputs = request.extensions().get::<DecoderInputs>().unwrap();
    inputs.0.lock().unwrap().push(body.map(Bytes::len));
    FailureContext::of(request, body)
}

#[rstest]
#[case::readable(256, StatusCode::UNAUTHORIZED)]
#[case::overflow(257, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn missing_key_after_text_intake(#[case] count: usize, #[case] status: StatusCode) {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let names = vec![r#""temperature""#; count].join(",");
    let body = format!(r#"{{"model":"m","prompt":"hi","allowed_openai_params":[{names}]}}"#);
    let headers = [("content-type", "application/json")];
    let mut incoming = request("POST", "/v1/completions", &headers, &body);
    let inputs = DecoderInputs::default();
    incoming.extensions_mut().insert(inputs.clone());
    incoming
        .extensions_mut()
        .insert(FailureDecoder(observe_input));
    let denied = authorized(&state, Some(SecretString::from("sk-master")), incoming)
        .await
        .expect_err("no credential was sent");
    let Some(StageFailure::ResolvedKey(failed)) = denied.failure.as_deref() else {
        panic!("the missing key must reach the resolved-key failure path");
    };
    assert_eq!(denied.response.status(), status);
    let readable = count == 256;
    let observed = inputs.0.lock().unwrap().clone();
    assert_eq!(observed, [readable.then_some(body.len())]);
    assert_eq!(
        failed.request_data.contains_key("allowed_openai_params"),
        readable
    );
    if !readable {
        let bytes = to_bytes(denied.response.into_body(), usize::MAX)
            .await
            .unwrap();
        let wire: WireError = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            wire.error.message,
            "allowed_openai_params exceeds 256 entries or 64 KiB"
        );
        assert_eq!(wire.error.kind, "invalid_request_error");
        assert_eq!(wire.error.param, None);
        assert_eq!(wire.error.code, "400");
    }
}
