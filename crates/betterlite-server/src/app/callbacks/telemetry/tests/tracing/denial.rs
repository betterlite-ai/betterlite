use super::{
    Boot, CHAT, ENDPOINT, LANGFUSE, MODEL, Mask, REMOTE, Recording, Source, VirtualKey,
    add_proxy_callbacks, assert_rejection, launch, lock, root,
};
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_model_patterns::denial::model_access_denied;
use betterlite_auth::jwt_permissions::scope::check_scope_based_access;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::jwt_settings::records::ScopeMapping;
use betterlite_error::proxy_error_types::{ModelAccessObject, ProxyErrorTypes};
use opentelemetry::trace::SpanKind;
use opentelemetry_sdk::trace::SpanData;
use rstest::rstest;
use std::sync::Arc;
use tower::ServiceExt as _;

const DENIED: &str = "ModelAccessDeniedProxyException";
const PROXY: &str = "ProxyException";
const ORIGINAL: &str = "ModelAccessDeniedHTTPException";
const CHAT_PATH: &str = "/v1/chat/completions";
const DEPLOYMENT: &str = "/openai/deployments/tracing-chat/chat/completions";
const MESSAGES: &str = r#"{"messages":[{"role":"user","content":"greet me"}]}"#;

#[derive(Clone, Copy, Debug)]
enum Denial {
    Typed,
    Backend,
    ProjectedGrant,
    SearchTool,
    OtherGrant,
    OtherDetail,
    OtherType,
    OtherStatus,
    Transformed,
}

#[async_trait]
impl MasterKeyResolver for Denial {
    async fn resolve(&self, _token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        let mapping = ScopeMapping {
            scope: "chat".to_owned(),
            models: Some(vec!["private-model".to_owned()]),
            routes: None,
        };
        let scopes = ["chat".to_owned()];
        let denied =
            check_scope_based_access(Some(&[mapping]), &scopes, Some("tracing-chat")).unwrap_err();
        // The JWT backend hands auth the public projection of the scope failure.
        let mut exception = as_proxy_exception(&denied).exception().clone();
        match self {
            Self::Typed | Self::Transformed => return Err(*denied),
            Self::Backend => {}
            Self::ProjectedGrant => {
                let grant = model_access_denied(
                    ModelAccessObject::Key,
                    &["private-model".to_owned()],
                    "tracing-chat",
                );
                exception.clone_from(grant.as_proxy_exception());
            }
            Self::SearchTool | Self::OtherGrant => {
                exception.error_type = ProxyErrorTypes::KeyModelAccessDenied.to_string();
                if matches!(self, Self::SearchTool) {
                    exception.param = Some("search_tool_name".to_owned());
                } else {
                    exception.param = Some("model".to_owned());
                    "unrelated".clone_into(&mut exception.message);
                }
            }
            Self::OtherDetail => "unrelated".clone_into(&mut exception.message),
            Self::OtherType => "bad_request_error".clone_into(&mut exception.error_type),
            Self::OtherStatus => "400".clone_into(&mut exception.code),
        }
        Err(AuthFailure::Proxy {
            exception,
            invalid_virtual_key: false,
        })
    }
}

#[rstest]
#[case::generic("otel", ENDPOINT, CHAT_PATH, CHAT, false)]
#[case::fallback("", ENDPOINT, CHAT_PATH, CHAT, false)]
#[case::wrapped("langfuse_otel", LANGFUSE, CHAT_PATH, CHAT, false)]
#[case::path_model("otel", ENDPOINT, DEPLOYMENT, MESSAGES, false)]
#[case::transformed("otel", ENDPOINT, CHAT_PATH, CHAT, true)]
#[tokio::test]
async fn virtual_key_model_denial(
    #[case] callback: &str,
    #[case] endpoint: &str,
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] replace: bool,
) {
    let boot = launch(
        MODEL,
        "127.0.0.1:1",
        callback,
        "NO_CONTENT",
        Recording::WithResolver,
    )
    .await;
    *lock(&boot.state.master_database_auth.resolver) = Some(Arc::new(VirtualKey {
        models: &["private-model"],
    }));
    if replace {
        add_proxy_callbacks(
            &boot.state.shared.proxy_logging,
            Arc::new(Source(Arc::new(Mask))),
        );
    }
    let status = StatusCode::FORBIDDEN;
    let wire = request_denied(&boot, path, body, status).await;
    let final_class = if replace {
        assert!(wire.contains(r#""type":"auth_error""#), "{wire}");
        assert!(wire.contains("access denied"), "{wire}");
        PROXY
    } else {
        assert!(
            wire.contains(r#""type":"key_model_access_denied""#),
            "{wire}"
        );
        assert!(wire.contains(r#""param":"model""#), "{wire}");
        assert!(wire.contains("tracing-chat"), "{wire}");
        DENIED
    };
    assert!(wire.contains(r#""code":"403""#), "{wire}");
    assert!(!wire.contains("private-model"));
    assert_denial(&boot.spans(endpoint), path, final_class, DENIED, status);
}

#[rstest]
#[case::projected_grant(Denial::ProjectedGrant, CHAT, StatusCode::FORBIDDEN, DENIED, "otel")]
#[case::search_permission(Denial::SearchTool, CHAT, StatusCode::FORBIDDEN, PROXY, "otel")]
#[case::unrelated_grant(Denial::OtherGrant, CHAT, StatusCode::FORBIDDEN, PROXY, "otel")]
#[case::typed(Denial::Typed, CHAT, StatusCode::FORBIDDEN, DENIED, "otel")]
#[case::jwt_backend(Denial::Backend, CHAT, StatusCode::FORBIDDEN, DENIED, "otel")]
#[case::different_message(Denial::OtherDetail, CHAT, StatusCode::FORBIDDEN, PROXY, "otel")]
#[case::different_type(Denial::OtherType, CHAT, StatusCode::FORBIDDEN, PROXY, "otel")]
#[case::different_code(Denial::OtherStatus, CHAT, StatusCode::BAD_REQUEST, PROXY, "otel")]
#[case::fallback(Denial::Typed, CHAT, StatusCode::FORBIDDEN, DENIED, "")]
#[case::replaced(Denial::Transformed, CHAT, StatusCode::FORBIDDEN, PROXY, "otel")]
#[case::deferred(Denial::Typed, "{", StatusCode::BAD_REQUEST, PROXY, "otel")]
#[tokio::test]
async fn model_scope_denial(
    #[case] denial: Denial,
    #[case] body: &'static str,
    #[case] status: StatusCode,
    #[case] final_class: &str,
    #[case] callback: &str,
) {
    let boot = launch(
        MODEL,
        "127.0.0.1:1",
        callback,
        "NO_CONTENT",
        Recording::WithResolver,
    )
    .await;
    *lock(&boot.state.master_database_auth.resolver) = Some(Arc::new(denial));
    if matches!(denial, Denial::Transformed) {
        add_proxy_callbacks(
            &boot.state.shared.proxy_logging,
            Arc::new(Source(Arc::new(Mask))),
        );
    }
    let _wire = request_denied(&boot, CHAT_PATH, body, status).await;
    let event = match denial {
        Denial::ProjectedGrant => DENIED,
        Denial::SearchTool
        | Denial::OtherGrant
        | Denial::OtherDetail
        | Denial::OtherType
        | Denial::OtherStatus => PROXY,
        Denial::Typed if callback.is_empty() => final_class,
        Denial::Typed | Denial::Transformed | Denial::Backend => ORIGINAL,
    };
    assert_denial(&boot.spans(ENDPOINT), CHAT_PATH, final_class, event, status);
}

async fn request_denied(boot: &Boot, path: &str, body: &'static str, status: StatusCode) -> String {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .header("traceparent", REMOTE)
        .header("authorization", "Bearer sk-virtual")
        .body(Body::from(body))
        .unwrap();
    let response = boot.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn assert_denial(
    spans: &[SpanData],
    path: &str,
    final_class: &str,
    event: &str,
    status: StatusCode,
) {
    assert!(!format!("{spans:?}").contains("private-model"));
    assert!(!spans.iter().any(|span| span.span_kind == SpanKind::Client));
    let server = root(spans);
    assert_rejection(server, final_class, event, status);
    let name = format!("auth {path}");
    let phase = spans
        .iter()
        .find(|span| span.name.as_ref() == name)
        .unwrap();
    assert_eq!(phase.parent_span_id, server.span_context.span_id());
    assert!(phase.end_time <= server.end_time);
    assert_rejection(phase, final_class, final_class, status);
}

#[rstest]
#[case::generic("otel", "NO_CONTENT", ENDPOINT)]
#[case::wrapped("langfuse_otel", "NO_CONTENT", LANGFUSE)]
#[case::content("langfuse_otel", "SPAN_AND_EVENT", LANGFUSE)]
#[tokio::test]
async fn event_only_missing_key(
    #[case] callback: &str,
    #[case] capture: &str,
    #[case] endpoint: &str,
) {
    let boot = launch(
        MODEL,
        "127.0.0.1:1",
        callback,
        capture,
        Recording::SuccessOnly,
    )
    .await;
    let response = boot.request(CHAT_PATH, CHAT, false).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let spans = boot.spans(endpoint);
    assert_rejection(root(&spans), PROXY, PROXY, StatusCode::UNAUTHORIZED);
}
