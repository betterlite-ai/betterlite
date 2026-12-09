mod support;

use axum::http::StatusCode;
use betterlite_core::api::realtime_ephemeral_ids::session::DEFAULT_REALTIME_MODEL;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use bytes::Bytes;
use serde_json::{Value, json};

use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::data::RealtimeCallsData;
use super::error::RealtimeFailure;
use super::ports::UpstreamAnswer;
use support::{
    ROUTED_MODEL, app, call, content_type, fake, mint, read, services, small_body_services,
};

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

    let responses = [
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            Some("application/sdp"),
            SDP,
        )
        .await,
        call(
            &application,
            "/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            Some("text/plain; charset=utf-8"),
            SDP,
        )
        .await,
        call(
            &application,
            "/openai/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    ];
    for response in responses {
        let (status, headers, body) = read(response).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(content_type(&headers), "application/sdp");
        assert_eq!(body.as_ref(), b"answer");
        assert!(headers.get("location").is_none());
        assert!(headers.get("x-provider-test").is_none());
    }

    // Each alias dispatches once, with the decrypted ephemeral key and the raw body bytes unchanged.
    let exchanges = fake.exchanges();
    assert_eq!(exchanges.len(), 3);
    for data in &exchanges {
        assert_eq!(data.ephemeral_key().unwrap(), "ep-test");
        assert_eq!(data.sdp_body.as_ref(), SDP);
        assert_eq!(data.model().unwrap(), "allowed");
    }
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
    for expires_at in [json!(1000), json!("1"), json!(1.5), Value::Null] {
        let token = encoded(json!({
            "v": "realtime_v1",
            "ephemeral_key": "ep-test",
            "model_id": "allowed",
            "expires_at": expires_at,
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
    }

    // isinstance(True, int) holds in Python, so a boolean expiry is 1 or 0 seconds.
    for flag in [true, false] {
        let token = encoded(json!({
            "v": "realtime_v1",
            "ephemeral_key": "ep-test",
            "model_id": "allowed",
            "expires_at": flag,
        }));
        authorization_error(
            call(
                &application,
                "/v1/realtime/calls",
                "",
                Some(&format!("Bearer {token}")),
                None,
                SDP,
            )
            .await,
            "Token has expired",
        )
        .await;
    }
}

#[tokio::test]
async fn webrtc_token_routing() {
    let fake = fake();
    let application = app(&services(&fake));

    let versioned = [
        (
            json!({"v": "realtime_v1", "ephemeral_key": "ep-test", "model_id": "allowed"}),
            "?model=other",
            "allowed",
        ),
        (
            json!({"v": "realtime_v1", "ephemeral_key": "ep-test", "model_id": ""}),
            "?model=other",
            "other",
        ),
        (
            json!({"v": "realtime_v1", "ephemeral_key": "ep-test", "model_id": ""}),
            "",
            DEFAULT_REALTIME_MODEL,
        ),
        (
            json!({"v": "realtime_v1", "ephemeral_key": "ep-test", "model_id": ""}),
            "?model=",
            DEFAULT_REALTIME_MODEL,
        ),
        (
            json!({"v": "realtime_v1", "ephemeral_key": "ep-test"}),
            "?model=other",
            "other",
        ),
    ];
    for (payload, query, expected) in versioned {
        let token = encoded(payload);
        let (status, _, _) = read(
            call(
                &application,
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
        let routed = fake.routed_models();
        assert_eq!(routed.last().map(String::as_str), Some(expected));
    }

    // The legacy token is itself the upstream key; an explicit empty query model is kept.
    let legacy = mint("ep-test");
    for (query, expected) in [
        ("?model=other", "other"),
        ("", DEFAULT_REALTIME_MODEL),
        ("?model=", ""),
        ("?model=first&model=", ""),
    ] {
        let (status, _, _) = read(
            call(
                &application,
                "/v1/realtime/calls",
                query,
                Some(&format!("Bearer {legacy}")),
                None,
                SDP,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let routed = fake.routed_models();
        assert_eq!(routed.last().map(String::as_str), Some(expected));
    }
    let dispatched = fake.exchanges();
    assert_eq!(
        dispatched.last().unwrap().ephemeral_key().unwrap(),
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
        fake.exchanges().last().unwrap().ephemeral_key().unwrap(),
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
        fake.exchanges().last().unwrap().ephemeral_key().unwrap(),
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

fn proxy_exception(
    message: &str,
    error_type: &str,
    param: Option<&str>,
    code: ExceptionCode,
) -> ProxyHookError {
    ProxyHookError::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from(message),
        error_type: String::from(error_type),
        param: param.map(str::to_owned),
        code,
        ..ProxyExceptionInit::default()
    })))
}

#[tokio::test]
async fn webrtc_dispatch_errors() {
    let fake = fake();
    let application = app(&services(&fake));
    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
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
    assert_eq!(fake.events(), ["enrich", "pre_call", "route", "dispatch"]);
    assert!(fake.post_failures().is_empty());

    // An HTTPException from the hook keeps its status, maps the OpenAI type and answers str()'s text.
    fake.pre_call_failure(ProxyHookError::Http {
        status: 403,
        detail: String::from("denied"),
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
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(content_type(&headers), "application/json");
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "403: denied",
            "type": "permission_error",
            "param": null,
            "code": "403",
        }})
    );
    let events = fake.events();
    assert_eq!(
        events[4..].to_vec(),
        ["enrich", "pre_call", "post_call_failure"]
    );
    assert_eq!(fake.post_failures().len(), 1);
    assert_eq!(fake.post_failures()[0].message, "403: denied");
    assert_eq!(fake.exchanges().len(), 1);

    // A ProxyException raised by the hook keeps its type, param and decimal code.
    fake.pre_call_failure(proxy_exception(
        "rate limited",
        "provider_error",
        Some("session"),
        ExceptionCode::Status(429),
    ));
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "rate limited",
            "type": "provider_error",
            "param": "session",
            "code": "429",
        }})
    );

    // A missing status and the literal "None" fall back through B003's mapping.
    fake.pre_call_failure(proxy_exception(
        "plain",
        "None",
        Some("None"),
        ExceptionCode::Absent,
    ));
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "plain",
            "type": "internal_server_error",
            "param": null,
            "code": "500",
        }})
    );

    // A GuardrailRaisedException carries its own message and status.
    fake.pre_call_failure(ProxyHookError::GuardrailRaised {
        message: String::from("blocked"),
        guardrail_name: Some(String::from("pii")),
        status: 400,
        blocked_content: true,
    });
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "blocked",
            "type": "invalid_request_error",
            "param": null,
            "code": "400",
        }})
    );

    // Any other hook error is a plain exception: 500, str(exception) and no carried fields.
    fake.pre_call_failure(ProxyHookError::Other(String::from("weird")));
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "weird",
            "type": "internal_server_error",
            "param": null,
            "code": "500",
        }})
    );
    assert_eq!(fake.post_failures().len(), 5);

    // A failure after routing calls the failure hook once with the current data.
    fake.dispatch_failure(RealtimeFailure::internal(String::from("boom")));
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "boom",
            "type": "internal_server_error",
            "param": null,
            "code": "500",
        }})
    );
    assert_eq!(fake.post_failures().len(), 6);
    assert_eq!(fake.post_failures()[5].message, "boom");

    fake.dispatch_failure(RealtimeFailure {
        message: String::from("no route"),
        error_type: Some(String::from("None")),
        param: Some(String::from("None")),
        status: Some(400),
    });
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "no route",
            "type": "invalid_request_error",
            "param": null,
            "code": "400",
        }})
    );

    // A non-success HTTP answer the SDK returns is copied as it stands, with no failure hook.
    fake.answer(UpstreamAnswer {
        status: 402,
        content_type: Some(String::from("text/plain")),
        body: Bytes::from_static(b"no credit"),
    });
    let failures_before = fake.post_failures().len();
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
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(content_type(&headers), "text/plain; charset=utf-8");
    assert_eq!(body.as_ref(), b"no credit");
    assert_eq!(fake.post_failures().len(), failures_before);

    // An SDK-raised HTTP error instead becomes the mapped envelope.
    fake.dispatch_failure(RealtimeFailure::http(
        400,
        String::from("provider exploded"),
    ));
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(&body),
        json!({"error": {
            "message": "provider exploded",
            "type": "invalid_request_error",
            "param": null,
            "code": "400",
        }})
    );

    // A routing failure raises inside the try block too: the hook sees the current data and the model is not dispatched.
    fake.route_failure(RealtimeFailure::http(400, String::from("no model")));
    let routed_before = fake.routed_models().len();
    let failures_before = fake.post_failures().len();
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&body)["error"]["message"], "no model");
    assert_eq!(fake.routed_models().len(), routed_before + 1);
    assert_eq!(fake.post_failures().len(), failures_before + 1);

    // An enrichment failure passes the pre-enrichment fields to the failure hook.
    fake.enrich_failure(RealtimeFailure::internal(String::from("enrich broke")));
    let failures_before = fake.post_failures().len();
    let routed_before = fake.routed_models().len();
    let (status, _, body) = read(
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
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_json(&body)["error"]["message"], "enrich broke");
    assert_eq!(fake.post_failures().len(), failures_before + 1);
    assert_eq!(fake.routed_models().len(), routed_before);
}

#[tokio::test]
async fn webrtc_bounded_body() {
    let fake = fake();
    let application = app(&services(&fake));
    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "expires_at": 5000,
    }));

    let oversized = vec![b'x'; 16 * 1024 * 1024 + 1];
    let (status, headers, body) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            &oversized,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(content_type(&headers), "application/json");
    let error = body_json(&body);
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(error["error"]["param"], "body");
    assert_eq!(error["error"]["code"], "request_too_large");
    assert!(fake.events().is_empty());
    assert!(fake.exchanges().is_empty());
    assert!(fake.post_failures().is_empty());

    // The body is read before the token's expiry is checked, so the size answer wins.
    let expired = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "expires_at": 999,
    }));
    let small = app(&small_body_services(&fake));
    let (status, _, body) = read(
        call(
            &small,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {expired}")),
            None,
            &[b'x'; 9],
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body_json(&body)["error"]["code"], "request_too_large");

    // An ordinary body below the limit still reaches the provider.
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
    assert_eq!(fake.exchanges().len(), 1);
}
