use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use bytes::Bytes;
use serde_json::json;

use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::super::error::RealtimeFailure;
use super::super::ports::UpstreamAnswer;
use super::support::{app, call, content_type, fake, read, services};
use super::{SDP, body_json, encoded};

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
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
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
    // The failure hook saw the data as it stood: the enriched fields.
    let posted_after_hook_failure = fake.post_data();
    assert_eq!(
        posted_after_hook_failure
            .last()
            .unwrap()
            .text_field("enriched")
            .unwrap(),
        "yes"
    );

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

    // isdecimal rejects a sign, so a signed code takes the generic branch's default.
    fake.pre_call_failure(proxy_exception(
        "signed",
        "provider_error",
        None,
        ExceptionCode::Text(String::from("+429")),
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
    assert_eq!(body_json(&body)["error"]["code"], "500");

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
    assert_eq!(fake.post_failures().len(), 6);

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
    assert_eq!(fake.post_failures().len(), 7);
    assert_eq!(fake.post_failures()[6].message, "boom");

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
    // The enrichment failed before its returned fields could replace the data.
    let posted_after_enrich_failure = fake.post_data();
    assert_eq!(
        posted_after_enrich_failure
            .last()
            .unwrap()
            .fields
            .get("enriched"),
        None
    );
}
