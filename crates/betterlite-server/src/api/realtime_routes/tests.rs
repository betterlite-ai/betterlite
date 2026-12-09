#![cfg(test)]

mod body;
mod dispatch_errors;
mod support;

use axum::Router;
use axum::http::StatusCode;
use betterlite_core::api::realtime_ephemeral_ids::session::DEFAULT_REALTIME_MODEL;
use bytes::Bytes;
use serde_json::{Value, json};

use super::data::RealtimeCallsData;
use super::ports::UpstreamAnswer;
use support::{Fake, ROUTED_MODEL, app, call, content_type, fake, mint, read, services};

const SDP: &[u8] = b"v=0\r\n";

fn body_json(body: &Bytes) -> Value {
    serde_json::from_slice(body.as_ref()).unwrap()
}

fn session_value(data: &RealtimeCallsData) -> Value {
    serde_json::to_value(data.fields.get("session").unwrap()).unwrap()
}

fn encoded(payload: Value) -> String {
    mint(&payload.to_string())
}

async fn authorization_error(response: axum::response::Response, message: &str) {
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(content_type(&headers), "application/json");
    assert_eq!(body_json(&body), json!({"error": message}));
}

async fn assert_sdp_answer(response: axum::response::Response) {
    let (status, headers, body) = read(response).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(content_type(&headers), "application/sdp");
    assert_eq!(body.as_ref(), b"answer");
    assert!(headers.get("location").is_none());
    assert!(headers.get("x-provider-test").is_none());
}

fn assert_alias_exchange(data: &RealtimeCallsData) {
    assert_eq!(data.text_field("openai_ephemeral_key").unwrap(), "ep-test");
    assert_eq!(data.sdp_body.as_ref(), SDP);
    assert_eq!(data.text_field("model").unwrap(), "allowed");
    // The fields add_litellm_data_to_request and pre_call_hook returned are the ones the call receives.
    assert_eq!(data.text_field("enriched").unwrap(), "yes");
    assert_eq!(data.text_field("pre_called").unwrap(), "yes");
}

async fn expiry_response(application: &Router, expires_at: Value) -> axum::response::Response {
    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "expires_at": expires_at,
    }));
    call(
        application,
        "/v1/realtime/calls",
        "",
        Some(&format!("Bearer {token}")),
        None,
        SDP,
    )
    .await
}

async fn assert_versioned_routed(
    application: &Router,
    fake: &Fake,
    model_id: Option<&str>,
    query: &str,
    expected: &str,
) {
    let mut payload = json!({"v": "realtime_v1", "ephemeral_key": "ep-test"});
    if let Some(model_id) = model_id {
        payload["model_id"] = json!(model_id);
    }
    let token = encoded(payload);
    let (status, _, _) = read(
        call(
            application,
            "/v1/realtime/calls",
            query,
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        fake.routed_models().last().map(String::as_str),
        Some(expected)
    );
}

async fn assert_legacy_routed(
    application: &Router,
    fake: &Fake,
    token: &str,
    query: &str,
    expected: &str,
) {
    let (status, _, _) = read(
        call(
            application,
            "/v1/realtime/calls",
            query,
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        fake.routed_models().last().map(String::as_str),
        Some(expected)
    );
}

#[tokio::test]
async fn webrtc_sdp_aliases() {
    let fake = fake();
    let application = app(&services(&fake));
    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "expires_at": 5000,
    }));

    assert_sdp_answer(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            Some("application/sdp"),
            SDP,
        )
        .await,
    )
    .await;
    assert_sdp_answer(
        call(
            &application,
            "/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            Some("text/plain; charset=utf-8"),
            SDP,
        )
        .await,
    )
    .await;
    assert_sdp_answer(
        call(
            &application,
            "/openai/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;

    // Each alias dispatches once, with the decrypted ephemeral key and the raw body bytes unchanged.
    let exchanges = fake.exchanges();
    assert_eq!(exchanges.len(), 3);
    assert_alias_exchange(&exchanges[0]);
    assert_alias_exchange(&exchanges[1]);
    assert_alias_exchange(&exchanges[2]);
    let events = fake.events();
    assert_eq!(events.len(), 12);
    assert_eq!(
        events[8..].to_vec(),
        vec!["enrich", "pre_call", "route", "dispatch"]
    );

    // The handler hands B1103 the request as it arrived.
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

    // A text media type from the provider keeps Starlette's charset; an absent one falls back to SDP.
    fake.answer(UpstreamAnswer {
        status: 200,
        content_type: Some(String::from("text/plain")),
        body: Bytes::from_static(b"plain"),
    });
    let (status, headers, body) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "text/plain; charset=utf-8");
    assert_eq!(body.as_ref(), b"plain");

    fake.answer(UpstreamAnswer {
        status: 200,
        content_type: None,
        body: Bytes::from_static(b"plain"),
    });
    let (status, headers, body) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/sdp");
    assert_eq!(body.as_ref(), b"plain");

    // A master key is not an encrypted ephemeral key: the proxy never authenticates it as one.
    let (status, headers, body) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some("Bearer sk-master"),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(content_type(&headers), "application/json");
    assert_eq!(
        body_json(&body),
        json!({"error": "Invalid or expired token"})
    );
    assert_eq!(fake.exchanges().len(), 5);
}

#[tokio::test]
async fn webrtc_authorization_failures() {
    let fake = fake();
    let application = app(&services(&fake));

    authorization_error(
        call(&application, "/v1/realtime/calls", "", None, None, SDP).await,
        "Missing or invalid Authorization header",
    )
    .await;
    authorization_error(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some("Basic x"),
            None,
            SDP,
        )
        .await,
        "Missing or invalid Authorization header",
    )
    .await;
    authorization_error(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some("bearer x"),
            None,
            SDP,
        )
        .await,
        "Missing or invalid Authorization header",
    )
    .await;
    authorization_error(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some("Bearer not-a-token"),
            None,
            SDP,
        )
        .await,
        "Invalid or expired token",
    )
    .await;
    authorization_error(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some("Bearer "),
            None,
            SDP,
        )
        .await,
        "Invalid or expired token",
    )
    .await;
    authorization_error(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!(
                "Bearer {}",
                encoded(json!({
                    "v": "realtime_v1",
                    "ephemeral_key": "ep-test",
                    "model_id": "allowed",
                    "expires_at": 999,
                }))
            )),
            None,
            SDP,
        )
        .await,
        "Token has expired",
    )
    .await;

    // isinstance(-1, int) holds too, so a negative integer expiry is checked and long past.
    authorization_error(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!(
                "Bearer {}",
                encoded(json!({
                    "v": "realtime_v1",
                    "ephemeral_key": "ep-test",
                    "model_id": "allowed",
                    "expires_at": -1,
                }))
            )),
            None,
            SDP,
        )
        .await,
        "Token has expired",
    )
    .await;

    // A ciphertext that decrypts to an empty string is not a token either.
    authorization_error(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {}", mint(""))),
            None,
            SDP,
        )
        .await,
        "Invalid or expired token",
    )
    .await;

    // Every rejection happens before the try block: no hook, no enrichment and no provider call.
    assert!(fake.events().is_empty());
    assert!(fake.exchanges().is_empty());
    assert!(fake.post_failures().is_empty());

    // now == expires_at is still valid; string, float and null expiries are never checked.
    let (status, _, _) = read(expiry_response(&application, json!(1000)).await).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, _) = read(expiry_response(&application, json!("1")).await).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, _) = read(expiry_response(&application, json!(1.5)).await).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, _) = read(expiry_response(&application, Value::Null).await).await;
    assert_eq!(status, StatusCode::CREATED);

    // isinstance(True, int) holds in Python, so a boolean expiry is 1 or 0 seconds.
    authorization_error(
        expiry_response(&application, json!(true)).await,
        "Token has expired",
    )
    .await;
    authorization_error(
        expiry_response(&application, json!(false)).await,
        "Token has expired",
    )
    .await;
}

#[tokio::test]
async fn webrtc_token_routing() {
    let fake = fake();
    let application = app(&services(&fake));

    assert_versioned_routed(
        &application,
        &fake,
        Some("allowed"),
        "?model=other",
        "allowed",
    )
    .await;
    assert_versioned_routed(&application, &fake, Some(""), "?model=other", "other").await;
    assert_versioned_routed(&application, &fake, Some(""), "", DEFAULT_REALTIME_MODEL).await;
    assert_versioned_routed(
        &application,
        &fake,
        Some(""),
        "?model=",
        DEFAULT_REALTIME_MODEL,
    )
    .await;
    assert_versioned_routed(&application, &fake, None, "?model=other", "other").await;

    // The legacy token is itself the upstream key; an explicit empty query model is kept.
    let legacy = mint("ep-test");
    assert_legacy_routed(&application, &fake, &legacy, "?model=other", "other").await;
    assert_legacy_routed(&application, &fake, &legacy, "", DEFAULT_REALTIME_MODEL).await;
    assert_legacy_routed(&application, &fake, &legacy, "?model=", "").await;
    assert_legacy_routed(&application, &fake, &legacy, "?model=first&model=", "").await;
    let dispatched = fake.exchanges();
    assert_eq!(
        dispatched
            .last()
            .unwrap()
            .text_field("openai_ephemeral_key")
            .unwrap(),
        "ep-test"
    );

    // Decrypted JSON that is not a versioned payload stays a legacy raw key, never a local rejection.
    let mismatched = json!({
        "v": "realtime_v2",
        "ephemeral_key": "nested",
        "model_id": "allowed",
    })
    .to_string();
    let token = mint(&mismatched);
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "?model=other",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        fake.exchanges()
            .last()
            .unwrap()
            .text_field("openai_ephemeral_key")
            .unwrap(),
        mismatched
    );
    let token = mint("{not json");
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        fake.exchanges()
            .last()
            .unwrap()
            .text_field("openai_ephemeral_key")
            .unwrap(),
        "{not json"
    );

    // Structured user and team IDs feed the minimal principal; empty or non-text values are None.
    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "user_id": "user-1",
        "team_id": "",
    }));
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let principal = fake.principals().last().cloned().unwrap();
    assert_eq!(principal.facts.user_id.as_deref(), Some("user-1"));
    assert_eq!(principal.facts.team_id, None);

    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "user_id": 7,
        "team_id": "team-9",
    }));
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let principal = fake.principals().last().cloned().unwrap();
    assert_eq!(principal.facts.user_id, None);
    assert_eq!(principal.facts.team_id.as_deref(), Some("team-9"));

    // A legacy token supplies no principal IDs at all.
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {legacy}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let principal = fake.principals().last().cloned().unwrap();
    assert_eq!(principal.facts.user_id, None);
    assert_eq!(principal.facts.team_id, None);

    // A transcription session nests the model under audio.input.transcription; any other type is realtime.
    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "session_type": "transcription",
    }));
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        session_value(fake.exchanges().last().unwrap()),
        json!({
            "type": "transcription",
            "audio": {"input": {"transcription": {"model": "allowed"}}},
        })
    );

    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "session_type": "unknown",
    }));
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        session_value(fake.exchanges().last().unwrap()),
        json!({"type": "realtime", "model": "allowed"})
    );

    // The deployment the router picked is what the SDK call receives.
    let routes = fake.exchange_routes();
    assert_eq!(routes.last().unwrap().litellm_model, ROUTED_MODEL);
    assert_eq!(
        routes.last().unwrap().api_base.as_deref(),
        Some("http://provider.test/v1")
    );
}
