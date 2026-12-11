use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::AuthContext;
use tower::ServiceExt as _;

use crate::ui_settings_routes::routes::routes;

use super::support::{Harness, json};

fn admin_context() -> AuthContext {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(
        "user_role".to_owned(),
        JsonData::String("proxy_admin".to_owned()),
    );
    fields.insert("user_id".to_owned(), JsonData::String("admin".to_owned()));
    fields.insert(
        "api_key".to_owned(),
        JsonData::String("sk-admin-secret".to_owned()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key builds");
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "key-owner".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

#[tokio::test]
async fn update_route_requires_an_authenticated_caller() {
    let harness = Harness::new(None, "{}", true);
    let response = routes(harness.state.clone())
        .keyed
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/update/ui_settings")
                .body(Body::from(r#"{"enable_chat_ui": false}"#))
                .expect("the request builds"),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(harness.store.writes().is_empty());
}

#[tokio::test]
async fn update_route_answers_an_admin_patch_and_audits_the_key_identity() {
    let harness = Harness::new(Some(r#"{"enable_chat_ui": true}"#), "{}", true);
    let response = routes(harness.state.clone())
        .keyed
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/update/ui_settings")
                .extension(admin_context())
                .body(Body::from(r#"{"disable_agents_for_internal_users": true}"#))
                .expect("the request builds"),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the body reads");
    let body: JsonValue = serde_json::from_slice(&bytes).expect("the body is JSON");
    assert_eq!(
        body["message"],
        json(r#""UI settings updated successfully""#)
    );
    assert_eq!(body["status"], json(r#""success""#));
    assert_eq!(
        body["settings"],
        json(r#"{"disable_agents_for_internal_users": true, "enable_chat_ui": true}"#)
    );
    let audits = harness.audit.calls();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].2.user_id.as_deref(), Some("admin"));
    assert!(audits[0].2.api_key.is_some());
}
