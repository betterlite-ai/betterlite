#![cfg(test)]

use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use jiff::tz::TimeZoneDatabase;

use crate::auth::auth_identity::AuthContext;

use super::{BudgetRouteState, delete_route, get_route, set};

const GROUP: &str = "production-models";
const DATABASE_MISSING: &str = r#"{"detail":{"error":"Database not connected."}}"#;
const INTERNAL_ERROR: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;

fn route_state(store: Option<PostgresStore>) -> Arc<BudgetRouteState> {
    Arc::new(BudgetRouteState {
        store: store.map(Arc::new),
        availability: Availability::default(),
        settings: BudgetResetSettings::default(),
        timezones: TimeZoneDatabase::from_env(),
    })
}

fn caller() -> Extension<AuthContext> {
    Extension(AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: "user-1".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: Some(UserIdentity {
                id: "user-1".to_owned(),
                external_id: None,
                user_name: None,
                email: None,
                display_name: None,
            }),
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    })
}

async fn text_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    String::from_utf8(bytes.to_vec()).expect("a UTF-8 body")
}

#[tokio::test]
async fn missing_store_answers_database_not_connected() {
    let get = get_route(
        State(route_state(None)),
        Some(caller()),
        Path(GROUP.to_owned()),
    )
    .await;
    assert_eq!(get.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(get).await, DATABASE_MISSING);

    let delete = delete_route(
        State(route_state(None)),
        Some(caller()),
        Path(GROUP.to_owned()),
    )
    .await;
    assert_eq!(delete.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(delete).await, DATABASE_MISSING);

    let put = set(
        State(route_state(None)),
        Some(caller()),
        Path(GROUP.to_owned()),
        Bytes::from_static(br#"{"max_budget": 5}"#),
    )
    .await;
    assert_eq!(put.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(put).await, DATABASE_MISSING);
}

#[tokio::test]
async fn connected_store_without_a_pool_reports_the_internal_error() {
    let response = get_route(
        State(route_state(Some(PostgresStore { pool: None }))),
        Some(caller()),
        Path(GROUP.to_owned()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(response).await, INTERNAL_ERROR);
}

#[tokio::test]
async fn unauthenticated_answers_before_the_database_check() {
    let response = get_route(State(route_state(None)), None, Path(GROUP.to_owned())).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = text_of(response).await;
    assert!(body.contains(r#""type":"auth_error""#), "{body}");
    assert!(body.contains(r#""param":"None""#), "{body}");
    assert!(body.contains(r#""code":"401""#), "{body}");
}
