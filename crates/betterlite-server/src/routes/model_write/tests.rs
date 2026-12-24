#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_server_base::auth_context::master_key_context;
use rstest::rstest;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::{Action, DenyAllOrgRoles, Endpoint, Pod, codec, handle, routes};
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, state_for};
use crate::state::audit_sink;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::model_team_assignment::types::StoredDeployment;
use betterlite_server_management::model_write::{Audit, Runtime as _};
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;
use std::str;
use std::sync::Arc;

#[rstest]
#[case::delete("/model/delete", r#"{"id":"missing"}"#, 500_u16)]
#[case::update("/model/update", r#"{"model_info":{"id":"missing"}}"#, 500_u16)]
#[case::required_id("/model/delete", "{}", 422_u16)]
#[case::invalid_id("/model/delete", r#"{"id":2}"#, 422_u16)]
#[tokio::test]
async fn validation_before_database(#[case] path: &str, #[case] body: &str, #[case] code: u16) {
    let state = state_for(&empty_config());
    let key = SecretString::from("route-test");
    let context = master_key_context(Some(&key), &key).unwrap().unwrap();
    let request = Request::post(path)
        .extension(context)
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = routes(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::from_u16(code).unwrap());
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    if code == 500 {
        assert!(text.contains("auth_error"));
        assert!(text.contains(r#""param":"None""#));
    } else {
        assert!(text.contains(r#""body","id""#));
    }
}

#[tokio::test]
async fn delete_requires_auth() {
    let state = state_for(&empty_config());
    let path = "/model/delete";
    let request = Request::post(path).body(Body::empty()).unwrap();
    let response = routes(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn update_reaches_the_writer() {
    let state = state_for(&empty_config());
    let endpoint = Arc::new(Endpoint {
        server: state,
        teams: Some(WriterTeamRows {
            writer: Arc::new(PostgresStore { pool: None }),
        }),
        access: TeamAccess {
            org_roles: Arc::new(DenyAllOrgRoles),
        },
        availability: Availability::default(),
    });
    let key = SecretString::from("route-test");
    let context = master_key_context(Some(&key), &key).unwrap().unwrap();
    let body = Bytes::from_static(br#"{"model_info":{"id":"missing"},"litellm_params":{}}"#);
    let response = Box::pin(handle(
        State(endpoint),
        Extension(Action::Update),
        Some(Extension(context)),
        body,
    ))
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(
        str::from_utf8(&bytes)
            .unwrap()
            .contains("Stored model write failed")
    );
}

#[tokio::test]
async fn snapshot_tracks_the_live_router() {
    let config = empty_config();
    let state = state_for(&config);
    let pod = Pod {
        server: &state,
        identity: CallerIdentity::default(),
        audit: audit_sink::Slot::parts(&state),
    };
    assert!(pod.snapshot().is_none());
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&config, false))
    );
    let snapshot = pod.snapshot().unwrap();
    assert!(snapshot.id_index.is_empty());
    assert!(pod.reload().await.live_after.unwrap().is_empty());
}

#[tokio::test]
async fn marker_and_audit_follow_the_write() {
    let state = state_for(&empty_config());
    let pod = Pod {
        server: &state,
        identity: CallerIdentity::default(),
        audit: audit_sink::Slot::parts(&state),
    };
    let cipher = codec(&state.config.general_settings.cipher);
    let existing = StoredDeployment {
        model_id: "saved".to_owned(),
        model_name: "router".to_owned(),
        blocked: false,
        litellm_params: JsonObject::new(),
        model_info: JsonObject::new(),
    };
    assert_eq!(
        pod.strategy(&cipher, &existing, None, true).unwrap(),
        Some(true)
    );
    assert_eq!(pod.strategy(&cipher, &existing, None, false).unwrap(), None);
    let baseline = Arc::strong_count(&pod.audit.sink);
    pod.schedule(Audit {
        id: "saved".to_owned(),
        actor: None,
        action: AuditAction::Deleted,
        before: "{}".to_owned(),
        after: None,
    });
    // The spawned future owns the sink until the current-thread runtime polls it.
    assert_eq!(
        Arc::strong_count(&pod.audit.sink),
        baseline.saturating_add(1)
    );
}
