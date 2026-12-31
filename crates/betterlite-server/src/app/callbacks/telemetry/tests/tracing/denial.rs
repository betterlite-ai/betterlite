use super::{
    CHAT, ENDPOINT, MODEL, Mask, REMOTE, Recording, Source, add_proxy_callbacks, assert_rejection,
    launch, lock, root,
};
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::jwt_permissions::scope::check_scope_based_access;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::jwt_settings::records::ScopeMapping;
use rstest::rstest;
use std::sync::Arc;
use tower::ServiceExt as _;

const DENIED: &str = "ModelAccessDeniedProxyException";
const PROXY: &str = "ProxyException";
const ORIGINAL: &str = "ModelAccessDeniedHTTPException";

#[derive(Clone, Copy, Debug)]
enum Denial {
    Typed,
    Backend,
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
        Recording::WithMaster,
    )
    .await;
    *lock(&boot.state.master_database_auth.resolver) = Some(Arc::new(denial));
    if matches!(denial, Denial::Transformed) {
        add_proxy_callbacks(
            &boot.state.shared.proxy_logging,
            Arc::new(Source(Arc::new(Mask))),
        );
    }
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("traceparent", REMOTE)
        .header("authorization", "Bearer sk-virtual")
        .body(Body::from(body))
        .unwrap();
    let response = boot.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let spans = boot.spans(ENDPOINT);
    assert!(!format!("{spans:?}").contains("private-model"));
    let event = match denial {
        Denial::OtherDetail | Denial::OtherType | Denial::OtherStatus => PROXY,
        Denial::Typed if callback.is_empty() => final_class,
        Denial::Typed | Denial::Transformed | Denial::Backend => ORIGINAL,
    };
    assert_rejection(root(&spans), final_class, event, status);
    let phase = spans
        .iter()
        .find(|span| span.name == "auth /v1/chat/completions")
        .unwrap();
    assert_rejection(phase, final_class, final_class, status);
}
