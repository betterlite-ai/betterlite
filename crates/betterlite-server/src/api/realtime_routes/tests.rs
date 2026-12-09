#![cfg(test)]

mod body;
mod dispatch_errors;
mod support;

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_core::api::realtime_ephemeral_ids::session::DEFAULT_REALTIME_MODEL;
use betterlite_models::decisions::Json;
use bytes::Bytes;
use tower::ServiceExt as _;

use super::RealtimeCallsData;
use super::ports::UpstreamAnswer;
use support::{
    Fake, ROUTED_MODEL, SDP, content_type, mint, read, sdp_call, setup, standard_sdp_call,
};

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn body_json(body: &Bytes) -> Json {
    serde_json::from_slice(body.as_ref()).unwrap()
}

fn session_value(data: &RealtimeCallsData) -> Json {
    data.fields.get("session").cloned().unwrap()
}

fn encoded(payload: &str) -> String {
    mint(payload)
}

fn error_field(body: &Json, field: &str) -> Json {
    let Json::Object(root) = body else {
        panic!("the error body is not an object");
    };
    let Some(Json::Object(error)) = root.get("error") else {
        panic!("the error body has no error object");
    };
    error.get(field).cloned().unwrap()
}

async fn assert_sdp_answer(response: Response) {
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(content_type(&headers), "application/sdp");
    assert_eq!(body.as_ref(), b"answer");
    assert!(headers.get("location").is_none());
    assert!(headers.get("x-provider-test").is_none());
}

async fn assert_created(response: Response) {
    let (status, ..) = read(response).await;
    assert_eq!(status, StatusCode::CREATED);
}

async fn assert_unauthorized(response: Response, message: &str) {
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(content_type(&headers), "application/json");
    assert_eq!(
        body_json(&body),
        json(&format!(r#"{{"error":"{message}"}}"#))
    );
}

fn assert_alias_exchange(data: &RealtimeCallsData) {
    assert_eq!(data.text_field("openai_ephemeral_key").unwrap(), "ep-test");
    assert_eq!(data.sdp_body.as_ref(), SDP);
    assert_eq!(data.text_field("model").unwrap(), "allowed");
    // The fields add_litellm_data_to_request and pre_call_hook returned are the ones the call receives.
    assert_eq!(data.text_field("enriched").unwrap(), "yes");
    assert_eq!(data.text_field("pre_called").unwrap(), "yes");
}

async fn send_payload(application: &Router, payload: &str) {
    let token = encoded(payload);
    let authorization = format!("Bearer {token}");
    let response = sdp_call(
        application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;
    assert_created(response).await;
}

async fn expiry_response(application: &Router, expires_at: &str) -> Response {
    let payload = format!(
        r#"{{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","expires_at":{expires_at}}}"#
    );
    let token = mint(&payload);
    let authorization = format!("Bearer {token}");
    sdp_call(
        application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await
}

async fn routed_model_with_token(
    fake: &Fake,
    application: &Router,
    token: &str,
    uri: &str,
) -> String {
    let authorization = format!("Bearer {token}");
    let response = sdp_call(application, uri, Some(&authorization), None).await;
    assert_created(response).await;
    fake.routed_models().last().cloned().unwrap()
}

async fn routed_model(fake: &Fake, application: &Router, payload: &str, query: &str) -> String {
    let uri = format!("/v1/realtime/calls{query}");
    routed_model_with_token(fake, application, &encoded(payload), &uri).await
}

async fn assert_legacy_key(fake: &Fake, application: &Router, plaintext: &str, uri: &str) {
    let token = mint(plaintext);
    let authorization = format!("Bearer {token}");
    let response = sdp_call(application, uri, Some(&authorization), None).await;
    assert_created(response).await;
    let exchanges = fake.exchanges();
    let last = exchanges.last().unwrap();
    assert_eq!(last.text_field("openai_ephemeral_key").unwrap(), plaintext);
}

#[tokio::test]
async fn webrtc_sdp_aliases() {
    let (fake, application, _) = setup();

    assert_sdp_answer(standard_sdp_call(&application, "/v1/realtime/calls").await).await;
    assert_sdp_answer(standard_sdp_call(&application, "/realtime/calls").await).await;
    assert_sdp_answer(standard_sdp_call(&application, "/openai/v1/realtime/calls").await).await;

    let exchanges = fake.exchanges();
    assert_eq!(exchanges.len(), 3);
    assert_alias_exchange(&exchanges[0]);
    assert_alias_exchange(&exchanges[1]);
    assert_alias_exchange(&exchanges[2]);
    let events = fake.events();
    assert_eq!(events.len(), 12);
    assert_eq!(
        events[8..].to_vec(),
        ["enrich", "pre_call", "route", "dispatch"]
    );

    let facts = fake.facts();
    assert_eq!(facts.len(), 3);
    let last = facts.last().unwrap();
    assert_eq!(last.method, "POST");
    assert_eq!(last.url, "http://localhost/v1/realtime/calls");
    assert_eq!(last.route, "/v1/realtime/calls");
    assert!(last.query.is_empty());
    assert!(
        last.headers
            .get("authorization")
            .unwrap()
            .starts_with("Bearer v2:gcm:")
    );
}

#[tokio::test]
async fn intake_facts_carry_the_client_host_and_no_arrival_stamp() {
    let (fake, application, authorization) = setup();
    let address: SocketAddr = "192.0.2.7:41000".parse().unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/realtime/calls")
        .header("authorization", authorization)
        .extension(ConnectInfo(address))
        .body(Body::from(SDP.to_vec()))
        .unwrap();

    let response = application.oneshot(request).await.unwrap();
    assert_created(response).await;
    let facts = fake.facts();
    let last = facts.last().unwrap();
    assert_eq!(last.client_host.as_deref(), Some("192.0.2.7"));
    // No user_api_key_auth dependency stamps litellm_received_at on this route.
    assert!(last.received_at.is_none());
}

#[tokio::test]
async fn incoming_media_type_does_not_change_the_sdp_body() {
    let (fake, application, authorization) = setup();
    let response = sdp_call(
        &application,
        "/realtime/calls",
        Some(&authorization),
        Some("text/plain; charset=utf-8"),
    )
    .await;

    assert_sdp_answer(response).await;
    let exchanges = fake.exchanges();
    assert_alias_exchange(exchanges.last().unwrap());
}

#[tokio::test]
async fn provider_text_media_type_keeps_the_charset() {
    let (fake, application, authorization) = setup();
    fake.answer(UpstreamAnswer {
        status: 200,
        content_type: Some(String::from("text/plain")),
        body: Bytes::from_static(b"plain"),
    });

    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "text/plain; charset=utf-8");
    assert_eq!(body.as_ref(), b"plain");
}

#[tokio::test]
async fn provider_missing_media_type_falls_back_to_sdp() {
    let (fake, application, authorization) = setup();
    fake.answer(UpstreamAnswer {
        status: 200,
        content_type: None,
        body: Bytes::from_static(b"plain"),
    });

    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/sdp");
    assert_eq!(body.as_ref(), b"plain");
}

#[tokio::test]
async fn a_master_key_is_not_an_encrypted_token() {
    let (fake, application, _) = setup();
    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some("Bearer sk-master"),
        None,
    )
    .await;

    assert_unauthorized(response, "Invalid or expired token").await;
    assert!(fake.exchanges().is_empty());
}

#[tokio::test]
async fn an_encrypted_empty_token_is_invalid() {
    let (fake, application, _) = setup();
    let token = mint("");
    let authorization = format!("Bearer {token}");
    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;

    assert_unauthorized(response, "Invalid or expired token").await;
    assert!(fake.exchanges().is_empty());
}

#[tokio::test]
async fn webrtc_authorization_failures() {
    let (fake, application, _) = setup();

    let missing = sdp_call(&application, "/v1/realtime/calls", None, None).await;
    assert_unauthorized(missing, "Missing or invalid Authorization header").await;

    let basic = sdp_call(&application, "/v1/realtime/calls", Some("Basic x"), None).await;
    assert_unauthorized(basic, "Missing or invalid Authorization header").await;

    let lowercase = sdp_call(&application, "/v1/realtime/calls", Some("bearer x"), None).await;
    assert_unauthorized(lowercase, "Missing or invalid Authorization header").await;

    let undecryptable = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some("Bearer not-a-token"),
        None,
    )
    .await;
    assert_unauthorized(undecryptable, "Invalid or expired token").await;

    let empty = sdp_call(&application, "/v1/realtime/calls", Some("Bearer "), None).await;
    assert_unauthorized(empty, "Invalid or expired token").await;

    let expired = expiry_response(&application, "999").await;
    assert_unauthorized(expired, "Token has expired").await;

    let negative = expiry_response(&application, "-1").await;
    assert_unauthorized(negative, "Token has expired").await;

    // Every rejection happens before the try block: no hook, no enrichment and no provider call.
    assert!(fake.events().is_empty());
    assert!(fake.exchanges().is_empty());
    assert!(fake.post_failures().is_empty());
}

#[tokio::test]
async fn expiry_equality_passes_and_other_json_types_are_unchecked() {
    let (fake, application, _) = setup();

    let at_boundary = expiry_response(&application, "1000").await;
    assert_created(at_boundary).await;

    let string_expiry = expiry_response(&application, r#""1""#).await;
    assert_created(string_expiry).await;

    let float_expiry = expiry_response(&application, "1.5").await;
    assert_created(float_expiry).await;

    let null_expiry = expiry_response(&application, "null").await;
    assert_created(null_expiry).await;

    // isinstance(True, int) holds in Python, so a boolean expiry is 1 or 0 seconds.
    let true_expiry = expiry_response(&application, "true").await;
    assert_unauthorized(true_expiry, "Token has expired").await;

    let false_expiry = expiry_response(&application, "false").await;
    assert_unauthorized(false_expiry, "Token has expired").await;

    assert_eq!(fake.exchanges().len(), 4);
}

#[tokio::test]
async fn webrtc_token_routing() {
    let (fake, application, _) = setup();

    let allowed = r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed"}"#;
    let chosen = routed_model(&fake, &application, allowed, "?model=other").await;
    assert_eq!(chosen, "allowed");

    let empty_model = r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":""}"#;
    let from_query = routed_model(&fake, &application, empty_model, "?model=other").await;
    assert_eq!(from_query, "other");
    let from_default = routed_model(&fake, &application, empty_model, "").await;
    assert_eq!(from_default, DEFAULT_REALTIME_MODEL);
    let from_empty_query = routed_model(&fake, &application, empty_model, "?model=").await;
    assert_eq!(from_empty_query, DEFAULT_REALTIME_MODEL);

    let no_model = r#"{"v":"realtime_v1","ephemeral_key":"ep-test"}"#;
    let without_model = routed_model(&fake, &application, no_model, "?model=other").await;
    assert_eq!(without_model, "other");
}

#[tokio::test]
async fn legacy_token_model_query_rules() {
    let (fake, application, _) = setup();
    let legacy = mint("ep-test");

    let from_query = routed_model_with_token(
        &fake,
        &application,
        &legacy,
        "/v1/realtime/calls?model=other",
    )
    .await;
    assert_eq!(from_query, "other");
    let from_default =
        routed_model_with_token(&fake, &application, &legacy, "/v1/realtime/calls").await;
    assert_eq!(from_default, DEFAULT_REALTIME_MODEL);
    let explicit_empty =
        routed_model_with_token(&fake, &application, &legacy, "/v1/realtime/calls?model=").await;
    assert_eq!(explicit_empty, "");
    let repeated = routed_model_with_token(
        &fake,
        &application,
        &legacy,
        "/v1/realtime/calls?model=first&model=",
    )
    .await;
    assert_eq!(repeated, "");

    let exchanges = fake.exchanges();
    let last = exchanges.last().unwrap();
    assert_eq!(last.text_field("openai_ephemeral_key").unwrap(), "ep-test");
}

#[tokio::test]
async fn unparsable_decrypted_payloads_stay_legacy_keys() {
    let (fake, application, _) = setup();
    let mismatched = r#"{"v":"realtime_v2","ephemeral_key":"nested","model_id":"allowed"}"#;

    assert_legacy_key(
        &fake,
        &application,
        mismatched,
        "/v1/realtime/calls?model=other",
    )
    .await;
    assert_legacy_key(&fake, &application, "{not json", "/v1/realtime/calls").await;
}

#[tokio::test]
async fn oversized_decrypted_payloads_stay_legacy_keys() {
    let (fake, application, _) = setup();
    // Over the 1 MiB decode cap, so the versioned fields are ignored and the key stays the plaintext.
    let padding = "x".repeat(1024 * 1024);
    let payload = format!(
        r#"{{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","pad":"{padding}"}}"#
    );

    let chosen = routed_model(&fake, &application, &payload, "?model=other").await;
    assert_eq!(chosen, "other");

    let exchanges = fake.exchanges();
    let last = exchanges.last().unwrap();
    assert_eq!(
        last.text_field("openai_ephemeral_key").unwrap(),
        payload.as_str()
    );
}

#[tokio::test]
async fn principal_ids_come_from_text_token_fields() {
    let (fake, application, _) = setup();
    send_payload(
        &application,
        r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","user_id":"user-1","team_id":""}"#,
    )
    .await;

    let principal = fake.principals().last().cloned().unwrap();
    assert_eq!(principal.facts.user_id.as_deref(), Some("user-1"));
    assert_eq!(principal.facts.team_id, None);
}

#[tokio::test]
async fn non_text_principal_ids_are_absent() {
    let (fake, application, _) = setup();
    send_payload(
        &application,
        r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","user_id":7,"team_id":"team-9"}"#,
    )
    .await;

    let principal = fake.principals().last().cloned().unwrap();
    assert_eq!(principal.facts.user_id, None);
    assert_eq!(principal.facts.team_id.as_deref(), Some("team-9"));
}

#[tokio::test]
async fn legacy_tokens_supply_no_principal_ids() {
    let (fake, application, _) = setup();
    let legacy = mint("ep-test");
    let authorization = format!("Bearer {legacy}");
    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;
    assert_created(response).await;

    let principal = fake.principals().last().cloned().unwrap();
    assert_eq!(principal.facts.user_id, None);
    assert_eq!(principal.facts.team_id, None);
}

#[tokio::test]
async fn transcription_sessions_nest_the_model() {
    let (fake, application, _) = setup();
    send_payload(
        &application,
        r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","session_type":"transcription"}"#,
    )
    .await;

    let exchanges = fake.exchanges();
    let last = exchanges.last().unwrap();
    assert_eq!(
        session_value(last),
        json(r#"{"type":"transcription","audio":{"input":{"transcription":{"model":"allowed"}}}}"#)
    );
}

#[tokio::test]
async fn unknown_session_types_become_realtime() {
    let (fake, application, _) = setup();
    send_payload(
        &application,
        r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed","session_type":"unknown"}"#,
    )
    .await;

    let exchanges = fake.exchanges();
    let last = exchanges.last().unwrap();
    assert_eq!(
        session_value(last),
        json(r#"{"type":"realtime","model":"allowed"}"#)
    );
}

#[tokio::test]
async fn the_routed_deployment_reaches_the_sdk_call() {
    let (fake, application, authorization) = setup();
    let response = sdp_call(
        &application,
        "/v1/realtime/calls",
        Some(&authorization),
        None,
    )
    .await;
    assert_created(response).await;

    let routes = fake.exchange_routes();
    let chosen = routes.last().unwrap();
    assert_eq!(chosen.litellm_model, ROUTED_MODEL);
    assert_eq!(chosen.api_base.as_deref(), Some("http://provider.test/v1"));
}
