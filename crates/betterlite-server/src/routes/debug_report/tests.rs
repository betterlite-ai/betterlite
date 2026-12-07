#![cfg(test)]

use std::collections::BTreeMap;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_reporting::bug_report::record::{EnvironmentReport, Surface};
use serde::Deserialize;
use tower::ServiceExt as _;

use super::routes;
use crate::app::edge::openapi::document_inputs;
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::state_for;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:\n  master_key: oracle-master\n  enforce_fallback_model_access: true\nlitellm_settings:\n  drop_params: true\n",
    )
    .unwrap()
}

fn caller(roles: Vec<Role>) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: String::from("user"),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles,
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: AuthError,
}

#[derive(Deserialize)]
struct AuthError {
    message: String,
    #[serde(rename = "type")]
    kind: String,
    param: String,
    code: String,
}

async fn get(application: Router, auth: Option<AuthContext>) -> (StatusCode, String) {
    let mut request = Request::get("/debug/report")
        .body(Body::empty())
        .expect("a GET request");
    if let Some(context) = auth {
        request.extensions_mut().insert(context);
    }
    let response = application
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is readable");
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("the body is UTF-8"),
    )
}

#[tokio::test]
async fn an_admin_reads_the_environment_report_of_the_running_config() {
    let application = routes(&state_for(&config()));
    let (status, text) = get(application, Some(caller(vec![Role::PlatformAdmin]))).await;
    assert_eq!(status, StatusCode::OK);
    let report: EnvironmentReport = serde_json::from_str(&text).expect("the environment report");
    assert_eq!(report.surface, Surface::Proxy);
    assert_eq!(report.litellm_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(report.python_version, "unknown");
    assert_eq!(
        report.config_lines,
        vec![
            String::from("general_settings.enforce_fallback_model_access = true"),
            String::from("litellm_settings.drop_params = true"),
        ]
    );
}

#[tokio::test]
async fn a_non_admin_is_forbidden_with_the_litellm_detail() {
    let application = routes(&state_for(&config()));
    let (status, text) = get(application, Some(caller(Vec::new()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let body: DetailBody = serde_json::from_str(&text).expect("the 403 detail");
    assert_eq!(body.detail, "Only proxy admins can read /debug/report");
}

#[test]
fn the_route_stays_out_of_the_openapi_document() {
    let inputs = document_inputs("", "test");
    assert!(!inputs.routes.is_empty());
    assert!(
        inputs
            .routes
            .iter()
            .all(|route| route.path != "/debug/report")
    );
}

#[tokio::test]
async fn a_missing_caller_gets_the_authentication_error() {
    let application = routes(&state_for(&config()));
    let (status, text) = get(application, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body: ErrorEnvelope = serde_json::from_str(&text).expect("the authentication error");
    assert_eq!(body.error.message, "the API key is not valid");
    assert_eq!(body.error.kind, "auth_error");
    assert_eq!(body.error.param, "None");
    assert_eq!(body.error.code, "401");
}
