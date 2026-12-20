use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;

use super::super::factory_route::{ProviderRouteCall, ProviderRouteDeps, provider_factory_route};
use super::super::routes::PassThroughRoutes;
use super::support::{
    FakeInfo, FakeProviders, RecordingRoutes, auth as key_auth, body as raw_body,
    credentials as router_credentials, request as build_request, response_bytes,
};
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};

struct Invocation<'call> {
    provider: &'call str,
    endpoint: &'call str,
    request: &'call mut Request,
    auth: &'call UserAPIKeyAuth,
}

async fn run(
    providers: &FakeProviders,
    credentials: &PassthroughEndpointRouter,
    routes: &dyn PassThroughRoutes,
    invocation: Invocation<'_>,
) -> Result<Response, Box<ProxyException>> {
    let Invocation {
        provider,
        endpoint,
        request,
        auth,
    } = invocation;
    provider_factory_route(
        &ProviderRouteDeps {
            providers,
            credentials,
            routes,
        },
        ProviderRouteCall {
            custom_llm_provider: provider,
            endpoint,
            request,
            response: Response::default(),
            auth,
        },
    )
    .await
}

async fn json_body(response: Response) -> JsonValue {
    serde_json::from_slice(&response_bytes(response).await).unwrap()
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn error_field<'body>(body: &'body JsonValue, field: &str) -> Option<&'body str> {
    body.get("error")
        .and_then(|error| error.get(field))
        .and_then(JsonValue::as_str)
}

struct FailingRoutes;

#[async_trait]
impl PassThroughRoutes for FailingRoutes {
    async fn call_route(
        &self,
        _params: PassThroughRouteParams,
        _call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        Err(Box::new(ProxyException {
            message: "route broke".to_owned(),
            error_type: "server_error".to_owned(),
            param: None,
            code: "500".to_owned(),
            openai_code: Some("500".to_owned()),
            headers: BTreeMap::new(),
            provider_specific_fields: BTreeMap::new(),
        }))
    }
}

async fn streaming_flag_for(request_body: &str) -> Option<bool> {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat",
        &[("content-type", "application/json")],
        raw_body(request_body),
    );
    run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    let calls = routes.take();
    calls[0].params.is_streaming_request
}

struct ConfiguredCall {
    info: Arc<FakeInfo>,
    routes: RecordingRoutes,
    response: Response,
}

async fn call_configured(body: &str) -> ConfiguredCall {
    let info = FakeInfo::new(
        Some("https://vllm.example/v1"),
        &[("x-api-key", "custom-key")],
    );
    let providers = FakeProviders::known(Some(Arc::clone(&info)));
    let credentials = router_credentials(&[("VLLM_API_KEY", "sk-vllm")]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "upstream-body");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat/completions",
        &[("content-type", "application/json")],
        raw_body(body),
    );
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat/completions",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    ConfiguredCall {
        info,
        routes,
        response,
    }
}

#[tokio::test]
async fn factory_route_relays_the_endpoint_response() {
    let configured = call_configured(r#"{"stream": true, "model": "m"}"#).await;
    assert_eq!(configured.response.status(), StatusCode::OK);
    assert_eq!(
        String::from_utf8(response_bytes(configured.response).await).unwrap(),
        "upstream-body"
    );
}

#[tokio::test]
async fn factory_route_calls_the_endpoint_with_the_provider_config() {
    let configured = call_configured(r#"{"stream": true, "model": "m"}"#).await;
    assert_eq!(configured.info.seen_key(), Some("sk-vllm".to_owned()));
    let calls = configured.routes.take();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.params.endpoint, "chat/completions");
    assert_eq!(
        call.params.target,
        "https://vllm.example/v1/chat/completions"
    );
    assert_eq!(call.params.is_streaming_request, Some(true));
    assert_eq!(call.params.custom_llm_provider, None);
    assert_eq!(
        header(&call.params.custom_headers, "x-api-key").as_deref(),
        Some("custom-key")
    );
    assert_eq!(call.method, "POST");
    assert_eq!(call.auth_user.as_deref(), Some("user-1"));
    assert_eq!(call.body, r#"{"stream": true, "model": "m"}"#);
}

#[tokio::test]
async fn factory_route_answers_404_for_a_provider_without_model_info() {
    let providers = FakeProviders::known(None);
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request("POST", "/v1/proxy/ollama/chat", &[], raw_body(""));
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "ollama",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = json_body(response).await;
    assert_eq!(
        body.get("detail").and_then(JsonValue::as_str),
        Some("Provider ollama not found")
    );
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_answers_404_for_a_provider_without_an_api_base() {
    let info = FakeInfo::new(None, &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request("POST", "/v1/proxy/vllm/chat", &[], raw_body(""));
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = json_body(response).await;
    assert_eq!(
        body.get("detail").and_then(JsonValue::as_str),
        Some("Provider vllm api base not found")
    );
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_answers_500_for_a_provider_name_that_is_not_a_provider() {
    let providers = FakeProviders::unknown();
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request("POST", "/v1/proxy/nope/chat", &[], raw_body(""));
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "nope",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = json_body(response).await;
    assert_eq!(error_field(&body, "message"), Some("Internal server error"));
    assert_eq!(error_field(&body, "type"), Some("internal_server_error"));
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_answers_500_for_an_api_base_that_is_not_a_url() {
    let info = FakeInfo::new(Some("not a url"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request("POST", "/v1/proxy/vllm/chat", &[], raw_body(""));
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_answers_500_for_an_endpoint_that_is_not_a_url() {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request("POST", "/v1/proxy/vllm/chat", &[], raw_body(""));
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat\ncompletions",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_answers_500_for_provider_headers_that_are_not_http_headers() {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[("bad header", "x")]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat",
        &[("content-type", "application/json")],
        raw_body(r#"{"model": "m"}"#),
    );
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_reads_the_json_stream_flag_by_truthiness() {
    assert_eq!(streaming_flag_for(r#"{"stream": true}"#).await, Some(true));
    assert_eq!(streaming_flag_for(r#"{"stream": 1}"#).await, Some(true));
    assert_eq!(streaming_flag_for(r#"{"stream": "yes"}"#).await, Some(true));
    assert_eq!(streaming_flag_for(r#"{"stream": 0}"#).await, Some(false));
    assert_eq!(streaming_flag_for(r#"{"stream": ""}"#).await, Some(false));
    assert_eq!(streaming_flag_for(r#"{"model": "m"}"#).await, Some(false));
}

#[tokio::test]
async fn factory_route_leaves_the_body_of_another_method_unread() {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "DELETE",
        "/v1/proxy/vllm/chat",
        &[("content-type", "application/json")],
        raw_body(r#"{"stream": true}"#),
    );
    run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    let calls = routes.take();
    assert_eq!(calls[0].params.is_streaming_request, Some(false));
    assert_eq!(calls[0].body, r#"{"stream": true}"#);
}

#[tokio::test]
async fn factory_route_reads_the_multipart_stream_field_by_truthiness() {
    let boundary = "X-BOUNDARY";
    let raw = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"stream\"\r\n\r\ntrue\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat",
        &[("content-type", content_type.as_str())],
        raw_body(&raw),
    );
    run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    let calls = routes.take();
    assert_eq!(calls[0].params.is_streaming_request, Some(true));
    assert_eq!(calls[0].body, raw);
}

#[tokio::test]
async fn factory_route_reports_invalid_json_as_a_body_error() {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat",
        &[("content-type", "application/json")],
        raw_body("{not json"),
    );
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(
        error_field(&body, "message"),
        Some("the request body is not valid JSON")
    );
    assert_eq!(error_field(&body, "type"), Some("invalid_request_error"));
    assert_eq!(error_field(&body, "param"), Some("request_body"));
    assert_eq!(error_field(&body, "code"), Some("400"));
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_reports_a_json_body_that_is_not_an_object() {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat",
        &[("content-type", "application/json")],
        raw_body("[1]"),
    );
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(
        error_field(&body, "message"),
        Some("the request body must be a JSON object")
    );
    assert_eq!(error_field(&body, "param"), Some("request_body"));
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_reports_a_malformed_multipart_body() {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = RecordingRoutes::answering(StatusCode::OK, "");
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat",
        &[("content-type", "multipart/form-data; boundary=X")],
        raw_body("not a form"),
    );
    let response = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    let detail = body.get("detail").and_then(JsonValue::as_str).unwrap();
    assert!(detail.starts_with("Invalid form payload: "));
    assert!(routes.take().is_empty());
}

#[tokio::test]
async fn factory_route_propagates_an_endpoint_error() {
    let info = FakeInfo::new(Some("https://vllm.example/v1"), &[]);
    let providers = FakeProviders::known(Some(info));
    let credentials = router_credentials(&[]);
    let routes = FailingRoutes;
    let key = key_auth(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    let mut incoming = build_request(
        "POST",
        "/v1/proxy/vllm/chat",
        &[("content-type", "application/json")],
        raw_body(r#"{"model": "m"}"#),
    );
    let error = run(
        &providers,
        &credentials,
        &routes,
        Invocation {
            provider: "vllm",
            endpoint: "chat",
            request: &mut incoming,
            auth: &key,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, "route broke");
}
