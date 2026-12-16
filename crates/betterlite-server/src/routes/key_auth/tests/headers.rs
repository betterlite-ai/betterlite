use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Extension;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::request_state::read_body_deferred;
use betterlite_auth::auth_key_validation::ValidationFailure;
use betterlite_models::decisions::Json;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    assert_empty_forbidden, body_bytes, state_from_yaml, state_with_master_key, upgrade_request,
    with_key_auth,
};
use crate::auth::auth_context_sources::rewrite::RawBodyAvailable;
use crate::auth::auth_identity::{AuthContext, StageInput};
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::auth::auth_route_patterns::{AuthSettings, key_auth::http_auth_stage};
use crate::auth::{auth_request_policy, request_body_safety};
use crate::virtual_key_auth::intake::Source;

#[rstest]
#[case::media("content-type", "application/json", true)]
#[case::encoding("content-encoding", "gzip", true)]
#[case::form("content-type", "Multipart/Form-Data; boundary=test", false)]
#[tokio::test]
async fn websocket_end_user_header(#[case] name: &str, #[case] value: &str, #[case] allowed: bool) {
    let state = state_from_yaml(&format!(
        "general_settings:\n  master_key: sk-master\n  user_header_name: {name}\n"
    ));
    let route = get(|Extension(identity): Extension<AuthContext>| async move {
        identity.principal.end_user.unwrap().id
    });
    let router = with_key_auth(Router::new().route("/v1/realtime", route), &state);
    let request = upgrade_request("/v1/realtime", &[("api-key", "sk-master"), (name, value)]);
    let response = router.oneshot(request).await.unwrap();
    if allowed {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_bytes(response).await, value.as_bytes());
    } else {
        assert_empty_forbidden(response).await;
    }
}

#[tokio::test]
async fn websocket_fallback_headers() {
    let state = state_with_master_key();
    let settings = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    let route = get(|headers: HeaderMap| async move {
        let types = headers
            .get_all("content-type")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(types, ["application/json; charset=utf-8", "text/plain"]);
        assert_eq!(headers.get("content-length").unwrap(), "0");
        assert_eq!(headers.get("content-encoding").unwrap(), "gzip");
        StatusCode::OK
    });
    let router = Router::new()
        .route("/v1/realtime", route)
        .layer(from_fn_with_state(settings, http_auth_stage));
    let request = upgrade_request(
        "/v1/realtime",
        &[
            ("api-key", "sk-master"),
            ("content-type", "application/json; charset=utf-8"),
            ("content-type", "text/plain"),
            ("content-length", "0"),
            ("content-encoding", "gzip"),
        ],
    );
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn key_auth_info_skips_rewrite() {
    let route = get(|raw: Option<Extension<RawBodyAvailable>>| async move {
        assert!(raw.is_none());
        StatusCode::OK
    });
    let router = with_key_auth(
        Router::new().route("/key/info", route),
        &state_with_master_key(),
    );
    let request = Request::get("/key/info")
        .header("authorization", "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[rstest]
#[case::api_key("api%5Fkey", "api_key")]
#[case::hyphen("API-Key", "API-Key")]
#[case::compact("apiKey", "apiKey")]
#[case::token("token", "token")]
#[case::access("access_token", "access_token")]
#[case::refresh("refreshToken", "refreshToken")]
#[case::secret("client_secret", "client_secret")]
#[tokio::test]
async fn websocket_query_credentials_are_private(#[case] encoded: &str, #[case] field: &str) {
    let path = format!("/v1/realtime?{encoded}=private%2Dvalue&user=alice&model=wrong");
    let (mut parts, _body) = upgrade_request(&path, &[]).into_parts();
    parts.extensions.insert(WebSocketBody {
        model: "blue".to_owned(),
    });
    let state = state_with_master_key();
    let mut source = Source {
        parts: &parts,
        bytes: &Bytes::new(),
        state: &state,
    };
    let parsed = read_body_deferred(&mut source).await.unwrap();
    assert_eq!(
        parsed.body.get("model"),
        Some(&Json::Text("blue".to_owned()))
    );
    assert_eq!(
        parsed.body.get("user"),
        Some(&Json::Text("alice".to_owned()))
    );
    assert_eq!(
        parsed.body.get(field),
        Some(&Json::Text("private-value".to_owned()))
    );
    let deferred_debug = format!("{parsed:?}");
    assert!(deferred_debug.contains(field));
    assert!(!deferred_debug.contains("private-value"));
    let failure = ValidationFailure {
        source: Box::new(AuthFailure::Other {
            message: "denied".to_owned(),
            param: None,
        }),
        identity: None,
        request_data: parsed.body,
    };
    let failure_debug = format!("{failure:?}");
    assert!(failure_debug.contains(field));
    assert!(!failure_debug.contains("private-value"));
}

#[tokio::test]
async fn websocket_bracketed_metadata_query_credentials_are_private() {
    let path =
        "/v1/realtime?metadata%5Blangsmith_api_key%5D=private%2Dlangsmith%2Dsecret&user=alice";
    let (mut parts, _body) = upgrade_request(path, &[]).into_parts();
    parts.extensions.insert(WebSocketBody {
        model: "blue".to_owned(),
    });
    let state = state_with_master_key();
    let mut source = Source {
        parts: &parts,
        bytes: &Bytes::new(),
        state: &state,
    };
    let parsed = read_body_deferred(&mut source).await.unwrap();
    let field = "metadata[langsmith_api_key]";
    assert_eq!(
        parsed.body.get(field),
        Some(&Json::Text("private-langsmith-secret".to_owned()))
    );
    assert_eq!(
        parsed.body.get("user"),
        Some(&Json::Text("alice".to_owned()))
    );
    let deferred_debug = format!("{parsed:?}");
    assert!(deferred_debug.contains(field));
    assert!(!deferred_debug.contains("private-langsmith-secret"));
    let failure = ValidationFailure {
        source: Box::new(AuthFailure::Other {
            message: "denied".to_owned(),
            param: None,
        }),
        identity: None,
        request_data: parsed.body,
    };
    let failure_debug = format!("{failure:?}");
    assert!(failure_debug.contains(field));
    assert!(!failure_debug.contains("private-langsmith-secret"));
}

#[tokio::test]
async fn websocket_json_encoded_query_credentials_are_private() {
    let path = "/v1/realtime?extra_body=%7B%22azure_ad_token%22%3A%22private%2Dazure%2Dsecret%22%2C%22api_base%22%3A%22https%3A%2F%2Fapi.example%22%7D";
    let (mut parts, _body) = upgrade_request(path, &[]).into_parts();
    parts.extensions.insert(WebSocketBody {
        model: "blue".to_owned(),
    });
    let state = state_with_master_key();
    let mut source = Source {
        parts: &parts,
        bytes: &Bytes::new(),
        state: &state,
    };
    let parsed = read_body_deferred(&mut source).await.unwrap();
    let Some(Json::Text(extra_body)) = parsed.body.get("extra_body") else {
        panic!("extra_body stays JSON text");
    };
    assert_eq!(
        extra_body.as_str(),
        r#"{"azure_ad_token":"private-azure-secret","api_base":"https://api.example"}"#
    );
    let deferred_debug = format!("{parsed:?}");
    assert!(deferred_debug.contains("extra_body"));
    assert!(!deferred_debug.contains("private-azure-secret"));
    let failure = ValidationFailure {
        source: Box::new(AuthFailure::Other {
            message: "denied".to_owned(),
            param: None,
        }),
        identity: None,
        request_data: parsed.body,
    };
    let failure_debug = format!("{failure:?}");
    assert!(failure_debug.contains("extra_body"));
    assert!(!failure_debug.contains("private-azure-secret"));
}

#[tokio::test]
async fn websocket_json_array_query_credentials_are_private() {
    let path = "/v1/realtime?extra_body=%5B%7B%22azure_ad_token%22%3A%22private%2Darray%2Dsecret%22%2C%22api_base%22%3A%22https%3A%2F%2Fapi.example%22%7D%5D";
    let (mut parts, _body) = upgrade_request(path, &[]).into_parts();
    parts.extensions.insert(WebSocketBody {
        model: "blue".to_owned(),
    });
    let state = state_with_master_key();
    let mut source = Source {
        parts: &parts,
        bytes: &Bytes::new(),
        state: &state,
    };
    let parsed = read_body_deferred(&mut source).await.unwrap();
    let Some(Json::Text(extra_body)) = parsed.body.get("extra_body") else {
        panic!("extra_body stays JSON text");
    };
    assert_eq!(
        extra_body.as_str(),
        r#"[{"azure_ad_token":"private-array-secret","api_base":"https://api.example"}]"#
    );
    let deferred_debug = format!("{parsed:?}");
    assert!(deferred_debug.contains("extra_body"));
    assert!(!deferred_debug.contains("private-array-secret"));
}

async fn policy_media(request: Request<Body>) -> StatusCode {
    let header = request.headers().get("content-type").unwrap();
    assert!(header.is_sensitive());
    assert_eq!(header, "Bearer sk-master");
    let context = request.extensions().get::<AuthContext>();
    let body = Bytes::from_static(br#"{"model":"blue","access_token":"private-stage-token"}"#);
    let Ok(StageInput::AuthRequestPolicy(policy_input)) =
        auth_request_policy::stage_input(&request, context, Some(&body))
    else {
        panic!("expected request policy");
    };
    let Ok(StageInput::RequestBodySafety(safety_input)) =
        request_body_safety::stage_input(&request, context, Some(&body))
    else {
        panic!("expected body safety");
    };
    let debug = format!("{policy_input:?} {safety_input:?}");
    assert!(debug.contains("AuthRequestPolicyStageInput"));
    assert!(debug.contains("RequestBodySafetyStageInput"));
    assert!(!debug.contains("Bearer sk-master"));
    assert!(!debug.contains("private-stage-token"));
    assert_eq!(
        policy_input.content_type.as_deref(),
        Some("application/json")
    );
    assert_eq!(
        safety_input.content_type.as_deref(),
        Some("application/json")
    );
    StatusCode::OK
}

#[tokio::test]
async fn websocket_content_type_credential_is_private() {
    let state = state_from_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: content-type\n",
    );
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(policy_media)),
        &state,
    );
    let request = upgrade_request(
        "/v1/realtime?model=blue",
        &[
            ("api-key", "sk-other"),
            ("content-type", "Bearer sk-master"),
        ],
    );
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

async fn forwarded_policy(request: Request<Body>) -> StatusCode {
    let header = request.headers().get("x-forwarded-for").unwrap();
    assert!(header.is_sensitive());
    assert_eq!(header, "Bearer sk-master");
    let context = request.extensions().get::<AuthContext>();
    let body = Bytes::from_static(br#"{"model":"blue","access_token":"private-forwarded-token"}"#);
    assert_forwarded_stage_redaction(&request, context, &body);
    assert_plain_stage_redaction(context);
    StatusCode::OK
}

fn assert_forwarded_stage_redaction(
    request: &Request<Body>,
    context: Option<&AuthContext>,
    body: &Bytes,
) {
    let Ok(StageInput::AuthRequestPolicy(policy_input)) =
        auth_request_policy::stage_input(request, context, Some(body))
    else {
        panic!("expected request policy");
    };
    let Ok(StageInput::RequestBodySafety(safety_input)) =
        request_body_safety::stage_input(request, context, Some(body))
    else {
        panic!("expected body safety");
    };
    let debug = format!("{policy_input:?} {safety_input:?}");
    assert!(debug.contains("AuthRequestPolicyStageInput"));
    assert!(debug.contains("RequestBodySafetyStageInput"));
    assert!(debug.contains("has_content_length: false"));
    assert!(debug.contains("has_forwarded_for: true"));
    assert!(debug.contains("has_client_host: false"));
    assert!(!debug.contains("sk-master"));
    assert!(!debug.contains("private-forwarded-token"));
    assert_eq!(
        policy_input.forwarded_for.as_deref(),
        Some("Bearer sk-master")
    );
}

fn assert_plain_stage_redaction(context: Option<&AuthContext>) {
    let mut plain = Request::builder()
        .method("POST")
        .uri("/v1/files")
        .header("content-type", "Bearer private-content-type")
        .header("content-length", "private-content-length")
        .body(Body::empty())
        .unwrap();
    if let Some(identity) = context {
        plain.extensions_mut().insert(identity.clone());
    }
    let plain_context = plain.extensions().get::<AuthContext>();
    let Ok(StageInput::AuthRequestPolicy(plain_policy)) =
        auth_request_policy::stage_input(&plain, plain_context, None)
    else {
        panic!("expected plain request policy");
    };
    let Ok(StageInput::RequestBodySafety(plain_safety)) =
        request_body_safety::stage_input(&plain, plain_context, None)
    else {
        panic!("expected plain body safety");
    };
    let plain_debug = format!("{plain_policy:?} {plain_safety:?}");
    assert!(plain_debug.contains("has_content_length: true"));
    assert!(plain_debug.contains("has_content_type: true"));
    assert!(plain_debug.contains("has_forwarded_for: false"));
    assert!(!plain_debug.contains("private-content-type"));
    assert!(!plain_debug.contains("private-content-length"));
    assert_eq!(
        plain_policy.content_type.as_deref(),
        Some("Bearer private-content-type")
    );
    assert_eq!(
        plain_safety.content_type.as_deref(),
        Some("Bearer private-content-type")
    );
}

#[tokio::test]
async fn websocket_forwarded_for_credential_is_private() {
    let state = state_from_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: x-forwarded-for\n",
    );
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(forwarded_policy)),
        &state,
    );
    let request = upgrade_request(
        "/v1/realtime?model=blue",
        &[
            ("api-key", "sk-other"),
            ("x-forwarded-for", "Bearer sk-master"),
        ],
    );
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
