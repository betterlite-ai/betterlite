#![cfg(test)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::delete;
use betterlite_config::sections::audit_events::Settings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use tower::ServiceExt as _;

use crate::cache_settings_read::route::stored_cipher;

use super::path::{CallbackPath, callback_path};
use super::{TeamLoggingState, route_table};

fn team_logging_state() -> TeamLoggingState {
    TeamLoggingState {
        store: None,
        cipher: stored_cipher(CipherSettings {
            signing_key: None,
            algorithm: Algorithm::XSalsa20Poly1305,
        }),
        access: Arc::new(TeamAccess {
            org_roles: Arc::new(DenyAllOrgRoles),
        }),
        audit: (
            Settings {
                store_audit_logs: Some(false),
                store_audit_logs_env: None,
                audit_log_callbacks: Vec::new(),
                s3_audit_callback_params: None,
            },
            PostgresStore { pool: None },
        ),
    }
}

struct DenyAllOrgRoles;

#[async_trait]
impl OrgRoles for DenyAllOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

// B057's delete handler shares the delete-shaped path with this GET in the app, so the test merges the same route
fn composed_router() -> Router {
    let delete_route: Router = Router::new().route(
        "/team/{team_id}/callback/{callback_name}",
        delete(|| async { StatusCode::OK }),
    );
    delete_route.merge(route_table(team_logging_state()))
}

async fn status_of(path: &str) -> StatusCode {
    composed_router().oneshot(get(path)).await.unwrap().status()
}

#[tokio::test]
async fn a_team_id_ending_in_callback_reaches_the_get_route() {
    assert_eq!(
        status_of("/team/team-a/callback/callback").await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_delete_shaped_path_without_the_callback_suffix_is_method_not_allowed() {
    assert_eq!(
        status_of("/team/team-a/callback/other").await,
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[tokio::test]
async fn a_static_callback_path_still_reaches_the_get_route() {
    assert_eq!(
        status_of("/team/team-a/callback").await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_slash_team_id_still_reaches_the_deep_alias() {
    assert_eq!(
        status_of("/team/team-a/other/callback").await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_deep_alias_path_that_ends_in_the_delete_shape_is_method_not_allowed() {
    assert_eq!(
        status_of("/team/team-a/other/callback/name").await,
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[tokio::test]
async fn an_alias_path_without_the_callback_suffix_is_not_found() {
    assert_eq!(status_of("/team/team-a/other").await, StatusCode::NOT_FOUND);
}

// the alias accepts any method, so the handler's own GET/HEAD check answers non-GET requests
#[tokio::test]
async fn a_non_get_method_on_the_alias_is_method_not_allowed() {
    let request = Request::builder()
        .method("POST")
        .uri("/team/team-a/other/callback")
        .body(Body::empty())
        .unwrap();
    let status = composed_router().oneshot(request).await.unwrap().status();
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[test]
fn a_delete_shaped_match_rebuilds_the_team_id_before_the_callback_suffix() {
    let segments = HashMap::from([
        (String::from("team_id"), String::from("team-a")),
        (String::from("callback_name"), String::from("callback")),
    ]);
    assert_eq!(
        callback_path(&segments),
        CallbackPath::Team(String::from("team-a/callback"))
    );
}

#[test]
fn a_delete_shaped_match_with_another_name_is_a_partial_match() {
    let segments = HashMap::from([
        (String::from("team_id"), String::from("team-a")),
        (String::from("callback_name"), String::from("other")),
    ]);
    assert_eq!(callback_path(&segments), CallbackPath::PartialMatch);
}

#[test]
fn the_alias_rebuilds_the_team_id_from_the_rest_of_the_path() {
    let segments = HashMap::from([
        (String::from("team_id"), String::from("team-a")),
        (String::from("rest"), String::from("other/callback")),
    ]);
    assert_eq!(
        callback_path(&segments),
        CallbackPath::Team(String::from("team-a/other"))
    );
}

#[test]
fn a_static_match_keeps_a_team_id_that_ends_in_callback() {
    let segments = HashMap::from([(String::from("team_id"), String::from("callback"))]);
    assert_eq!(
        callback_path(&segments),
        CallbackPath::Team(String::from("callback"))
    );
}

#[test]
fn an_alias_path_without_the_callback_suffix_is_unknown() {
    let segments = HashMap::from([
        (String::from("team_id"), String::from("team-a")),
        (String::from("rest"), String::from("other")),
    ]);
    assert_eq!(callback_path(&segments), CallbackPath::Unknown);
}

#[test]
fn a_match_without_a_team_id_is_unknown() {
    assert_eq!(callback_path(&HashMap::new()), CallbackPath::Unknown);
}

// a trailing slash leaves an empty last segment, which Starlette's [^/]+ callback_name never matches
#[test]
fn an_alias_tail_with_an_empty_last_segment_is_unknown() {
    let segments = HashMap::from([
        (String::from("team_id"), String::from("team-a")),
        (String::from("rest"), String::from("other/callback/")),
    ]);
    assert_eq!(callback_path(&segments), CallbackPath::Unknown);
}
