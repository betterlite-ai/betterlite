use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth::auth_identity::StageFailure;
use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;
use crate::virtual_key_auth::Denied;
use crate::virtual_key_auth::internal_job;
use crate::virtual_key_auth::lifecycle;
use crate::virtual_key_auth::ports::{InternalAdmission, PrincipalProjection};
use crate::virtual_key_auth::tests::support::*;

struct StoredHashResolver {
    stored: &'static str,
    calls: AtomicUsize,
}

impl StoredHashResolver {
    fn new(stored: &'static str) -> Self {
        Self {
            stored,
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl MasterKeyResolver for StoredHashResolver {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if hashed_token == self.stored {
            return Ok(token(&[
                ("token", JsonData::String(self.stored.to_owned())),
                ("user_id", JsonData::String("user-1".to_owned())),
            ]));
        }
        Err(AuthFailure::Http {
            detail: "invalid virtual key".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: true,
        })
    }
}

struct RecordingAdmission {
    route: Mutex<Option<String>>,
    calls: AtomicUsize,
}

impl RecordingAdmission {
    fn new() -> Self {
        Self {
            route: Mutex::new(None),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl InternalAdmission for RecordingAdmission {
    async fn admit(
        &self,
        _auth: &mut UserAPIKeyAuth,
        _state: &Arc<ServerState>,
        route: &str,
        _request_data: &JsonObject,
        _reservation: &ReservationSlot<ReservationHandle>,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        *self.route.lock().expect("the route slot locks") = Some(route.to_owned());
        Ok(None)
    }
}

fn internal_state(resolver: &Arc<StoredHashResolver>) -> Arc<ServerState> {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let port: Arc<dyn MasterKeyResolver> = Arc::<StoredHashResolver>::clone(resolver);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(port);
    state
}

#[tokio::test]
async fn internal_hash_not_external_bearer() {
    let resolver = Arc::new(StoredHashResolver::new("stored-hash"));
    let state = internal_state(&resolver);
    let hash = SecretString::from("stored-hash".to_owned());
    let master_key = SecretString::from("sk-master".to_owned());
    let uri = Uri::from_static("/v1/embeddings");
    let headers = HeaderMap::new();
    let authorized = Box::pin(internal_job::authorize(
        &state,
        &master_key,
        job(&hash, &uri, &headers, b""),
    ))
    .await
    .expect("the server-owned hash resolves without the external prefix rules");
    assert_eq!(
        token_view(&authorized.token).user_id.as_deref(),
        Some("user-1")
    );
    assert_eq!(
        route_of(&authorized.token).as_deref(),
        Some("/v1/embeddings")
    );
    assert!(authorized.principal.is_some());
    assert_eq!(resolver.calls.load(Ordering::Acquire), 1_usize);

    let external_master = Some(SecretString::from("sk-master"));
    let denied = authorized_external(&state, external_master, "stored-hash").await;
    assert_eq!(denied_status(&denied), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resolver.calls.load(Ordering::Acquire),
        1_usize,
        "an external bearer never presents the stored hash to the resolver"
    );
}

async fn authorized_external(
    state: &Arc<ServerState>,
    master_key: Option<SecretString>,
    presented: &str,
) -> Denied {
    let header = format!("Bearer {presented}");
    let request = request("GET", "/v1/models", &[("authorization", &header)], "");
    authorized(state, master_key, request)
        .await
        .expect_err("the external bearer path rejects a stored hash")
}

#[tokio::test]
async fn internal_resolve_before_safety() {
    let resolver = Arc::new(StoredHashResolver::new("stored-hash"));
    let mut state = state_yaml(
        "general_settings:\n  master_key: sk-master\n  allowed_routes:\n    - /v1/embeddings\n",
    );
    let port: Arc<dyn MasterKeyResolver> = Arc::<StoredHashResolver>::clone(&resolver);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(port);
    let hash = SecretString::from("stored-hash".to_owned());
    let master_key = SecretString::from("sk-master".to_owned());
    let uri = Uri::from_static("/v1/models");
    let headers = HeaderMap::new();
    let failure = Box::pin(internal_job::authorize(
        &state,
        &master_key,
        job(&hash, &uri, &headers, b""),
    ))
    .await
    .expect_err("the pre-db route check rejects the job");
    assert!(matches!(
        failure.failure.as_ref(),
        StageFailure::AuthRequestPolicy(_)
    ));
    assert_eq!(
        resolver.calls.load(Ordering::Acquire),
        1_usize,
        "the resolver runs before the route safety check"
    );
}

#[tokio::test]
async fn internal_forced_admission_recovery() {
    let resolver = Arc::new(StoredHashResolver::new("stored-hash"));
    let mut state = internal_state(&resolver);
    let admission = Arc::new(RecoveringAdmission::new(token(&[(
        "user_id",
        JsonData::String("recovered-user".to_owned()),
    )])));
    let port: Arc<dyn InternalAdmission> = Arc::<RecoveringAdmission>::clone(&admission);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .internal_admission = Some(port);
    let hash = SecretString::from("stored-hash".to_owned());
    let master_key = SecretString::from("sk-master".to_owned());
    let uri = Uri::from_static("/v1/embeddings");
    let headers = HeaderMap::new();
    let authorized = Box::pin(internal_job::authorize(
        &state,
        &master_key,
        job(&hash, &uri, &headers, b""),
    ))
    .await
    .expect("the forced admission recovers the job");
    assert_eq!(admission.calls.load(Ordering::Acquire), 1_usize);
    assert_eq!(
        token_view(&authorized.token).user_id.as_deref(),
        Some("recovered-user")
    );
    assert!(authorized.principal.is_none());
}

#[tokio::test]
async fn internal_raw_route_and_principal_error_propagates() {
    let resolver = Arc::new(StoredHashResolver::new("stored-hash"));
    let mut state = internal_state(&resolver);
    let admission = Arc::new(RecordingAdmission::new());
    let port: Arc<dyn InternalAdmission> = Arc::<RecordingAdmission>::clone(&admission);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .internal_admission = Some(port);
    let hash = SecretString::from("stored-hash".to_owned());
    let master_key = SecretString::from("sk-master".to_owned());
    let uri = Uri::from_static("/v1/embeddings");
    let headers = HeaderMap::new();
    let authorized = Box::pin(internal_job::authorize(
        &state,
        &master_key,
        job(&hash, &uri, &headers, b""),
    ))
    .await
    .expect("the job authenticates");
    assert_eq!(
        admission
            .route
            .lock()
            .expect("the route slot locks")
            .as_deref(),
        Some("/v1/embeddings")
    );
    assert_eq!(
        route_of(&authorized.token).as_deref(),
        Some("/v1/embeddings")
    );
}

#[tokio::test]
async fn internal_principal_error_propagates() {
    let resolver = Arc::new(StoredHashResolver::new("stored-hash"));
    let mut state = internal_state(&resolver);
    let principal = Arc::new(FailingPrincipal::new());
    let port: Arc<dyn PrincipalProjection> = Arc::<FailingPrincipal>::clone(&principal);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .principal = port;
    let hash = SecretString::from("stored-hash".to_owned());
    let master_key = SecretString::from("sk-master".to_owned());
    let uri = Uri::from_static("/v1/embeddings");
    let headers = HeaderMap::new();
    let failure = Box::pin(internal_job::authorize(
        &state,
        &master_key,
        job(&hash, &uri, &headers, b""),
    ))
    .await
    .expect_err("a principal error propagates from the internal path");
    assert!(matches!(failure.failure.as_ref(), StageFailure::Unhandled));
    assert_eq!(principal.calls.load(Ordering::Acquire), 1_usize);
    assert_eq!(
        stage_failure_response(&failure.failure).status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

// the internal job path runs the production admission with force_virtual_key_checks=True
#[tokio::test]
async fn production_admission_refuses_an_agent_key() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let mut auth = token(&[
        ("user_id", JsonData::String("user-1".to_owned())),
        ("agent_id", JsonData::String("agent-1".to_owned())),
    ]);
    let request_data = JsonObject::new();
    let Err(failure) = internal_job::ProductionAdmission
        .admit(&mut auth, &state, "/v1/embeddings", &request_data)
        .await
    else {
        panic!("an agent key without a managed port is refused");
    };
    assert_eq!(
        stage_failure_response(&failure).status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

// api_key_header: the raw Authorization text, empty when the caller sent none
#[test]
fn raw_authorization_keeps_the_bearer_text() {
    let with_header = request(
        "GET",
        "/v1/models",
        &[("authorization", "Bearer sk-test")],
        "",
    );
    assert_eq!(
        lifecycle::raw_authorization(&with_header).expose_secret(),
        "Bearer sk-test"
    );
    let without_header = request("GET", "/v1/models", &[], "");
    assert_eq!(
        lifecycle::raw_authorization(&without_header).expose_secret(),
        ""
    );
}

// an OAuth2 or JWT caller's admission runs on the dispatched path, before the handler
#[tokio::test]
async fn dispatched_admission_runs_before_the_handler() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let master = SecretString::from("sk-master".to_owned());
    let auth = token(&[
        ("user_id", JsonData::String("user-1".to_owned())),
        ("agent_id", JsonData::String("agent-1".to_owned())),
    ]);
    let (parts, _body) = request("POST", "/v1/embeddings", &[], "").into_parts();
    let bytes = Bytes::new();
    let context = lifecycle::context(&state, &parts, &auth);
    let call = lifecycle::DispatchedCall {
        state: Arc::clone(&state),
        parts,
        bytes,
        token: auth,
        context,
        master: Some(master),
        failure_response: stage_failure_response,
    };
    let denied = match Box::pin(lifecycle::dispatched_request(call)).await {
        Ok(_request) => panic!("an agent key is refused before the handler runs"),
        Err(denied) => denied,
    };
    assert_eq!(denied_status(&denied), StatusCode::SERVICE_UNAVAILABLE);
}
