#![cfg(test)]

use axum::body::Body;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use rstest::rstest;

use super::upstream::{configured_gateway, deployment_gateway, finish};
use super::{CREATE, GET, HERO, form, request, send};

#[tokio::test]
async fn credential_failure() {
    let auth = "azure_ad_token: oidc/source, client_id: client, tenant_id: tenant";
    let (app, server) = configured_gateway("200 OK", HERO, "azure/sora-2", "", auth);
    let call = request(Method::GET, GET);
    let (headers, body) = send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(headers.contains_key("x-litellm-call-id"));
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(body.pointer("/error/code").unwrap(), "500");
    assert!(!body.to_string().contains("oidc/source"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::create(
    Method::POST,
    CREATE,
    "POST /openai/v1/videos/characters",
    "azure/sora-2"
)]
#[case::lookup(
    Method::GET,
    GET,
    "GET /openai/v1/videos/characters/char_9",
    "azure/sora-2"
)]
#[case::configured(
    Method::GET,
    GET,
    "GET /openai/v1/videos/characters/char_9",
    "sora-2, custom_llm_provider: azure"
)]
#[case::declared(
    Method::GET,
    GET,
    "GET /openai/v1/videos/characters/char_9",
    "openai/sora-2, custom_llm_provider: azure"
)]
#[case::prefix(
    Method::GET,
    GET,
    "GET /openai/v1/videos/characters/char_9",
    "azure/command-a-03-2025"
)]
#[tokio::test]
async fn azure_character(
    #[case] method: Method,
    #[case] path: &str,
    #[case] expected: &str,
    #[case] model: &str,
) {
    let (app, server) = deployment_gateway("200 OK", HERO, model, "");
    let (_, body) = send(app, request(method, path), StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(HERO).unwrap());
    let wire = finish(server).await.unwrap();
    assert_eq!(wire.line, format!("{expected} HTTP/1.1"));
    let headers = wire.head.to_ascii_lowercase();
    assert!(headers.contains("api-key: sk-upstream"));
}

#[rstest]
#[case::deployment(
    Method::GET,
    GET,
    "azure_ad_token: stored",
    "stored",
    "stable/characters/char_9"
)]
#[case::request(
    Method::POST,
    CREATE,
    "azure_ad_token: stored",
    "caller",
    "override/characters"
)]
#[case::environment(
    Method::GET,
    GET,
    "api_key: null",
    "ambient",
    "stable/characters/char_9"
)]
#[tokio::test]
async fn azure_credentials(
    #[case] method: Method,
    #[case] path: &str,
    #[case] credential: &str,
    #[case] token: &str,
    #[case] suffix: &str,
) {
    let model = "azure/sora-2, api_version: stable";
    let (app, server) = configured_gateway("200 OK", HERO, model, "", credential);
    let mut call = request(method.clone(), path);
    if method == Method::POST {
        *call.body_mut() = Body::from(form(
            &[
                ("name", "hero"),
                ("api_version", "override"),
                ("azure_ad_token", "caller"),
            ],
            true,
        ));
    }
    let (_, body) = send(app, call, StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(HERO).unwrap());
    let sent = finish(server).await.unwrap();
    assert_eq!(
        sent.line,
        format!("{method} /openai/v1/videos?api-version={suffix} HTTP/1.1")
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {token}"))
    );
}
