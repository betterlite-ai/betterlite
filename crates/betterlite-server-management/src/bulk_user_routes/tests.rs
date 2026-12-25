#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::{AuthContext, master_key_context};
use rstest::rstest;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{BulkUsers, Call, Failure, routes};
use crate::list_api::problem::ManagementProblem;
use crate::management_envelopes::ProblemDetail;
use crate::user_contracts::bulk_delete::{
    BulkDeleteUserRequest, BulkDeleteUsersResponse, UserDeleteResult,
};
use crate::user_contracts::bulk_new::{BulkNewUserItem, BulkNewUserResponse};

const CREATE: &str = "/management/v1/users/bulk";
const DELETE: &str = "/management/v1/users/bulk_delete";
const CREATED: &str = r#"{"data":[{"user_id":"first","success":true,"teams":[],"error":"partial team failure"},{"user_id":"second","success":false,"error":"duplicate"}],"meta":{"total_requested":2,"created":1,"failed":1}}"#;
const DELETED: &str = r#"[{"user_id":"second","success":false,"error":"missing"},{"user_id":"first","success":true,"teams_removed":["team"]}]"#;

#[derive(Default)]
struct Captured {
    ids: Vec<Option<String>>,
    keys: Vec<bool>,
    changed_by: Option<String>,
    role: Option<UserRole>,
}

#[derive(Debug, thiserror::Error)]
enum BackendError {
    #[error(transparent)]
    Driver(#[from] io::Error),
    #[error("HTTP {status}: {detail}")]
    Http { status: u16, detail: &'static str },
}

struct Backend {
    capture: Arc<Mutex<Captured>>,
    failure: Option<u16>,
}

impl Backend {
    fn outcome(&self) -> Result<(), Failure<BackendError>> {
        match self.failure {
            None => Ok(()),
            Some(403) => Err(Failure::Problem(ManagementProblem(ProblemDetail {
                r#type: "urn:litellm:error:forbidden".to_owned(),
                title: "Forbidden".to_owned(),
                status: 403,
                detail: "scoped rejection".to_owned(),
                allowed: Some(vec!["kept".to_owned()]),
            }))),
            Some(400) => Err(Failure::Exception(BackendError::Http {
                status: 400,
                detail: "private inner detail",
            })),
            Some(_) => Err(Failure::Exception(BackendError::Driver(io::Error::other(
                "private driver detail",
            )))),
        }
    }
}

#[async_trait]
impl BulkUsers for Backend {
    type Error = BackendError;

    async fn create(
        &self,
        users: &[BulkNewUserItem],
        call: &Call<'_>,
    ) -> Result<BulkNewUserResponse, Failure<Self::Error>> {
        let mut captured = self.capture.lock().unwrap();
        captured.ids = users
            .iter()
            .map(|user| user.request.base.user_id.clone().flatten())
            .collect();
        captured.keys = users
            .iter()
            .map(|user| user.request.auto_create_key)
            .collect();
        captured.role = key_identity(call.auth).user_role;
        drop(captured);
        self.outcome()?;
        Ok(serde_json::from_str(CREATED).unwrap())
    }

    async fn delete(
        &self,
        data: &BulkDeleteUserRequest,
        call: &Call<'_>,
        changed_by: Option<&str>,
    ) -> Result<Vec<UserDeleteResult>, Failure<Self::Error>> {
        let mut captured = self.capture.lock().unwrap();
        captured.ids = data.user_ids.iter().cloned().map(Some).collect();
        captured.changed_by = changed_by.map(str::to_owned);
        captured.role = key_identity(call.auth).user_role;
        drop(captured);
        self.outcome()?;
        Ok(serde_json::from_str(DELETED).unwrap())
    }
}

fn app(connected: bool, failure: Option<u16>) -> (Router, Arc<Mutex<Captured>>) {
    let captured = Arc::new(Mutex::new(Captured::default()));
    let backend = connected.then(|| Backend {
        capture: Arc::clone(&captured),
        failure,
    });
    let key = SecretString::from("master");
    let auth = master_key_context(Some(&key), &key).unwrap().unwrap();
    (
        routes(backend)
            .layer(Extension(auth))
            .layer(Extension(TaskTracker::new())),
        captured,
    )
}

async fn send(
    app: Router,
    path: &str,
    body: &str,
    changed_by: Option<&str>,
) -> (StatusCode, String, String) {
    let mut request = Request::post(path).header("content-type", "application/json");
    if let Some(actor) = changed_by {
        request = request.header("litellm-changed-by", actor);
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    (
        status,
        content_type,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

#[tokio::test]
async fn bulk_create_mixed() {
    let (router, capture) = app(true, None);
    let (status, content_type, body) = send(
        router,
        CREATE,
        r#"{"users":[{"user_id":"first"},{"user_id":"second","auto_create_key":true}]}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/json");
    let actual: BulkNewUserResponse = serde_json::from_str(&body).unwrap();
    let expected: BulkNewUserResponse = serde_json::from_str(CREATED).unwrap();
    assert_eq!(
        serde_json::to_string(&actual).unwrap(),
        serde_json::to_string(&expected).unwrap()
    );
    assert_eq!(capture.lock().unwrap().role, Some(UserRole::ProxyAdmin));
    assert_eq!(capture.lock().unwrap().keys, [false, true]);
    assert_eq!(
        capture.lock().unwrap().ids,
        [Some("first".to_owned()), Some("second".to_owned())]
    );
}

#[tokio::test]
async fn bulk_delete_mixed() {
    let (router, capture) = app(true, None);
    let (status, _, body) = send(router, DELETE, r#"{"user_ids":["second","first"]}"#, None).await;
    assert_eq!(status, StatusCode::OK);
    let result: BulkDeleteUsersResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        result.data,
        serde_json::from_str::<Vec<UserDeleteResult>>(DELETED).unwrap()
    );
    assert_eq!(
        capture.lock().unwrap().ids,
        [Some("second".to_owned()), Some("first".to_owned())]
    );
}

#[rstest]
#[case::create(CREATE, r#"{"users":[{}],"extra":1}"#)]
#[case::row(CREATE, r#"{"users":[{"extra":1}]}"#)]
#[case::delete(DELETE, r#"{"user_ids":["x"],"extra":1}"#)]
#[case::invite(CREATE, r#"{"users":[{"send_invite_email":true}]}"#)]
#[tokio::test]
async fn unknown_body_422(#[case] path: &str, #[case] payload: &str) {
    let (router, capture) = app(false, None);
    let (status, content_type, body) = send(router, path, payload, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(content_type, "application/problem+json");
    assert!(body.contains("urn:litellm:error:invalid-request-body"));
    assert!(capture.lock().unwrap().ids.is_empty());
}

#[tokio::test]
async fn unknown_delete_query() {
    let (router, _) = app(false, None);
    let (status, content_type, body) = send(
        router,
        &format!("{DELETE}?z=1&a=2&z=3"),
        r#"{"user_ids":["x"]}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(content_type, "application/problem+json");
    let problem: ProblemDetail = serde_json::from_str(&body).unwrap();
    assert_eq!(problem.r#type, "urn:litellm:error:unknown-query-parameter");
    assert_eq!(problem.allowed, Some(Vec::new()));
    assert!(problem.detail.contains("a, z"));
}

#[tokio::test]
async fn create_ignores_unknown_query() {
    let (router, _) = app(true, None);
    assert_eq!(
        send(
            router,
            &format!("{CREATE}?anything=1"),
            r#"{"users":[{}]}"#,
            None
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[rstest]
#[case::create(CREATE, r#"{"users":[{}]}"#)]
#[case::delete(DELETE, r#"{"user_ids":["x"]}"#)]
#[tokio::test]
async fn no_db_problem_503(#[case] path: &str, #[case] payload: &str) {
    let (router, _) = app(false, None);
    let (status, content_type, body) = send(router, path, payload, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(content_type, "application/problem+json");
    let problem: ProblemDetail = serde_json::from_str(&body).unwrap();
    assert_eq!(problem.r#type, "urn:litellm:error:database-not-connected");
    assert_eq!(problem.title, "Database not connected");
    assert_eq!(problem.status, 503);
    assert!(!body.contains("allowed"));
}

#[tokio::test]
async fn management_problem_passthrough() {
    let (router, _) = app(true, Some(403));
    let (status, content_type, body) = send(router, DELETE, r#"{"user_ids":["x"]}"#, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(
        body,
        r#"{"type":"urn:litellm:error:forbidden","title":"Forbidden","status":403,"detail":"scoped rejection","allowed":["kept"]}"#
    );
}

async fn driver_problem(path: &str, payload: &str, action: &str) {
    let (router, _) = app(true, Some(500));
    let (status, content_type, body) = send(router, path, payload, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(content_type, "application/problem+json");
    let problem: ProblemDetail = serde_json::from_str(&body).unwrap();
    assert_eq!(problem.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(problem.title, "Internal server error");
    assert_eq!(problem.status, 500);
    assert!(problem.detail.contains(action));
    assert!(!body.contains("private driver detail"));
    assert!(!body.contains("allowed"));
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::actor(Some("operator@example.com"))]
#[tokio::test]
async fn changed_by_forwarded(#[case] actor: Option<&str>) {
    let (router, capture) = app(true, None);
    assert_eq!(
        send(router, DELETE, r#"{"user_ids":["x"]}"#, actor).await.0,
        StatusCode::OK
    );
    assert_eq!(capture.lock().unwrap().changed_by.as_deref(), actor);
}

#[tokio::test]
async fn default_no_key() {
    let (router, capture) = app(true, None);
    assert_eq!(
        send(router, CREATE, r#"{"users":[{}]}"#, None).await.0,
        StatusCode::OK
    );
    assert_eq!(capture.lock().unwrap().keys, [false]);
}

#[rstest]
#[case::create_empty(CREATE, "users", "{}", 0, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::create_limit(CREATE, "users", "{}", 500, StatusCode::OK)]
#[case::create_over(CREATE, "users", "{}", 501, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::delete_empty(DELETE, "user_ids", "\"x\"", 0, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::delete_limit(DELETE, "user_ids", "\"x\"", 500, StatusCode::OK)]
#[case::delete_over(DELETE, "user_ids", "\"x\"", 501, StatusCode::UNPROCESSABLE_ENTITY)]
#[tokio::test]
async fn five_hundred_boundary(
    #[case] path: &str,
    #[case] field: &str,
    #[case] row: &str,
    #[case] count: usize,
    #[case] expected: StatusCode,
) {
    let (router, _) = app(true, None);
    let payload = format!("{{\"{field}\":[{}]}}", vec![row; count].join(","));
    assert_eq!(send(router, path, &payload, None).await.0, expected);
}

#[rstest]
#[case::create("/users/bulk")]
#[case::delete("/users/bulk_delete")]
#[tokio::test]
async fn prefixed_routes_only(#[case] path: &str) {
    let (router, _) = app(true, None);
    let response = router
        .oneshot(Request::post(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_driver_problem_500() {
    driver_problem(CREATE, r#"{"users":[{}]}"#, "create").await;
}

#[tokio::test]
async fn delete_driver_problem_500() {
    driver_problem(DELETE, r#"{"user_ids":["x"]}"#, "delete").await;
}

#[rstest]
#[case::create(CREATE, r#"{"users":[{}]}"#)]
#[case::delete(DELETE, r#"{"user_ids":["x"]}"#)]
#[tokio::test]
async fn inner_http_error_becomes_problem(#[case] path: &str, #[case] payload: &str) {
    let (router, _) = app(true, Some(400));
    let (status, content_type, body) = send(router, path, payload, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(content_type, "application/problem+json");
    let problem: ProblemDetail = serde_json::from_str(&body).unwrap();
    assert_eq!(problem.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(problem.status, 500);
    assert!(!body.contains("private inner detail"));
}

#[rstest]
#[case::create(CREATE)]
#[case::delete(DELETE)]
#[tokio::test]
async fn missing_bearer_precedes_validation(#[case] path: &str) {
    let captured = Arc::new(Mutex::new(Captured::default()));
    let router = routes(Some(Backend {
        capture: Arc::clone(&captured),
        failure: None,
    }))
    .layer(Extension(TaskTracker::new()));
    let (status, content_type, body) = send(router, path, "{}", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(content_type, "application/json");
    assert!(body.contains("auth_error"));
    assert!(captured.lock().unwrap().ids.is_empty());
}

#[tokio::test]
async fn non_admin_route_denied() {
    let captured = Arc::new(Mutex::new(Captured::default()));
    let backend = Backend {
        capture: Arc::clone(&captured),
        failure: Some(403),
    };
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"user_role":"internal_user"}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let caller = AuthContext {
        principal: principal_from_key(
            &auth,
            Projection {
                auth_method: AuthMethod::ApiKey,
                issuer: None,
                subject_fallback: None,
                scopes: &[],
                credential_ref: None,
                network: None,
            },
        ),
    };
    let router = routes(Some(backend))
        .layer(Extension(caller))
        .layer(Extension(TaskTracker::new()));
    let (status, content_type, body) =
        send(router, DELETE, r#"{"user_ids":["other"]}"#, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(content_type, "application/problem+json");
    assert!(body.contains("scoped rejection"));
    assert_eq!(captured.lock().unwrap().role, Some(UserRole::InternalUser));
}
