use betterlite_http::interactions::base::Logging;
use betterlite_http::interactions::get::asynchronous::async_get_interaction;
use betterlite_http::interactions::lifecycle::{
    InteractionLifecycleConfig, InteractionsHttpHandler,
};
use indexmap::IndexMap;

use super::super::GoogleInteractionsConfig;
use super::super::error::GoogleInteractionError;
use super::support::{
    StreamHarness, assert_header, assert_json, assert_provider_status, clients, get_provider,
    get_request, hidden_header, lifecycle_provider, lifecycle_request, params_for, secret, serving,
    studio_config, upstream,
};
use crate::studio_interactions::error::StudioInteractionError;

#[tokio::test]
async fn studio_reads_get_uses_encoded_id_and_keeps_only_headers() {
    let body = r#"{"id":"a/b c?d#e%","status":"completed","usage":{"input_tokens":3}}"#;
    let server = serving("200 OK", &[("x-reply", "seen")], body);
    let params = params_for(&server);
    let key = secret("typed-key");
    let mut request = get_request("a/b c?d#e%", &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let response = async_get_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "GET /v1beta/interactions/a%2Fb%20c%3Fd%23e%25 HTTP/1.1"
    );
    assert_header(&sent.head, "x-goog-api-key", "typed-key");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_header(&sent.head, "Api-Revision", "2026-05-20");
    assert_eq!(response.id.as_deref(), Some("a/b c?d#e%"));
    assert_eq!(response.status.as_deref(), Some("completed"));
    assert_eq!(
        hidden_header(&response, "headers", "x-reply").as_deref(),
        Some("seen")
    );
    assert_eq!(response.hidden_params.get("additional_headers"), None);
}

#[tokio::test]
async fn studio_reads_get_keeps_gemini_error_on_non_json_reply() {
    let server = serving(
        "404 Not Found",
        &[("x-goog-request", "r")],
        "missing interaction",
    );
    let params = params_for(&server);
    let key = secret("typed-key");
    let mut request = get_request("int-1", &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let failure = async_get_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .err()
        .expect("the 404 fails");
    let error = get_provider(failure);
    assert_provider_status(&error, 404, "missing interaction");
    let GoogleInteractionError::Studio(StudioInteractionError::Gemini {
        status,
        body,
        headers,
    }) = error
    else {
        panic!("a non-JSON get reply is a Gemini error");
    };
    assert_eq!(status, 404);
    assert_eq!(body, "missing interaction");
    assert_eq!(headers.get("x-goog-request").map(String::as_str), Some("r"));
    server.finish().expect("the fixture saw the request");
}

#[tokio::test]
async fn studio_reads_delete_204_answers_success_and_id() {
    let server = serving("204 No Content", &[], "");
    let params = params_for(&server);
    let key = secret("typed-key");
    let mut request = lifecycle_request("id/with space", &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut handler = InteractionsHttpHandler {
        config: &config,
        clients: clients(),
        logging: Logging::default(),
        supplied: None,
    };
    let deleted = handler.async_delete_interaction(&request).await.unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "DELETE /v1beta/interactions/id%2Fwith%20space HTTP/1.1"
    );
    assert_header(&sent.head, "x-goog-api-key", "typed-key");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_header(&sent.head, "Api-Revision", "2026-05-20");
    assert!(deleted.success);
    assert_eq!(deleted.id.as_deref(), Some("id/with space"));
}

#[tokio::test]
async fn studio_reads_delete_404_is_status_with_body() {
    let server = serving(
        "404 Not Found",
        &[("x-goog-request", "r")],
        "missing interaction",
    );
    let params = params_for(&server);
    let key = secret("typed-key");
    let mut request = lifecycle_request("int-1", &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut handler = InteractionsHttpHandler {
        config: &config,
        clients: clients(),
        logging: Logging::default(),
        supplied: None,
    };
    let failure = handler
        .async_delete_interaction(&request)
        .await
        .err()
        .expect("the 404 fails");
    let error = lifecycle_provider(failure);
    assert_provider_status(&error, 404, "missing interaction");
    let GoogleInteractionError::Status {
        status,
        message,
        headers,
    } = error
    else {
        panic!("a failing delete status is the Status error");
    };
    assert_eq!(status, 404);
    assert_eq!(message, "missing interaction");
    assert_eq!(headers.get("x-goog-request").map(String::as_str), Some("r"));
    server.finish().expect("the fixture saw the request");
}

#[test]
fn studio_reads_delete_response_turns_a_404_into_gemini_error() {
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let answer = upstream(404, &[("x-goog-request", "r")], "missing interaction");
    let mut logging = Logging::default();
    let error =
        <GoogleInteractionsConfig as InteractionLifecycleConfig>::transform_delete_response(
            &config,
            &answer,
            &mut logging,
            "int-1",
        )
        .err()
        .expect("the 404 fails");
    assert_provider_status(&error, 404, "missing interaction");
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::Gemini { status: 404, .. })
    ));
}

#[tokio::test]
async fn studio_reads_cancel_posts_to_cancel_suffix_with_encoded_id() {
    let body =
        r#"{"id":"int/1 x","status":"cancelled","extra_count":123456789012345678901234567890}"#;
    let server = serving("200 OK", &[], body);
    let params = params_for(&server);
    let key = secret("typed-key");
    let mut request = lifecycle_request("int/1 x", &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut handler = InteractionsHttpHandler {
        config: &config,
        clients: clients(),
        logging: Logging::default(),
        supplied: None,
    };
    let result = handler.async_cancel_interaction(&request).await.unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "POST /v1beta/interactions/int%2F1%20x:cancel HTTP/1.1"
    );
    assert_header(&sent.head, "x-goog-api-key", "typed-key");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_header(&sent.head, "Api-Revision", "2026-05-20");
    assert_json(&sent.body, "{}");
    assert_eq!(result.id.as_deref(), Some("int/1 x"));
    assert_eq!(result.status.as_deref(), Some("cancelled"));
    assert_eq!(
        serde_json::to_string(&result.extra).unwrap(),
        r#"{"extra_count":123456789012345678901234567890}"#
    );
}
