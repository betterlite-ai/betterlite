mod create;
mod error;
mod members;
mod profile;
mod tests;
mod validation;

use std::sync::{Arc, PoisonError};

use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{post, put};
use axum::{Json, Router};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::scim_access_reconciliation::cleanup::postgres::PostgresScimUserReferences;
use betterlite_server_management::scim_access_reconciliation::key_blocks::ports::AuthStoreKeyEviction;
use betterlite_server_management::scim_access_reconciliation::key_blocks::postgres::PostgresScimKeyRows;
use betterlite_server_management::scim_projections::content_type::set_scim_content_type;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_records::user::User;
use betterlite_server_management::scim_user_delete::ScimUserDeletion;
use uuid::Uuid;

use self::error::LifecycleError;
use self::members::Members;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::routes::{team_member_delete, team_member_writes};
use crate::state::ServerState;

const COLLECTION: &str = "/scim/v2/Users";
const RESOURCE: &str = "/scim/v2/Users/{user_id}";

pub(crate) fn admits(route: &str, method: &str) -> bool {
    match method {
        "POST" => route == COLLECTION,
        "PUT" | "DELETE" => check_route_access(route, &[RESOURCE]),
        _ => false,
    }
}

struct Service {
    state: Arc<ServerState>,
    members: Members,
    publish: PublishTasks,
    new_id: fn() -> Uuid,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (add, _) = team_member_writes::enrollment(state);
    let members = Members {
        add,
        remove: team_member_delete::engine::build(state),
    };
    Router::new()
        .route(COLLECTION, post(post_user))
        .route(RESOURCE, put(put_user).delete(delete_user))
        .route_layer(middleware::from_fn(require_auth))
        .with_state(Arc::new(Service {
            state: Arc::clone(state),
            members,
            publish: PublishTasks::default(),
            new_id: Uuid::new_v4,
        }))
}

async fn require_auth(request: Request, next: Next) -> Response {
    let extensions = request.extensions();
    if extensions.get::<AuthContext>().is_some() || extensions.get::<UserAPIKeyAuth>().is_some() {
        return next.run(request).await;
    }
    unauthenticated()
}

struct Session<'service> {
    service: &'service Service,
    store: &'service PostgresStore,
    invalidation: &'service AuthInvalidation,
    endpoint: Option<Arc<RedisAuthPubSub>>,
}

impl Service {
    fn session(&self, user_id: Option<&str>) -> Result<Session<'_>, LifecycleError> {
        let store = self
            .state
            .shared
            .db
            .as_deref()
            .ok_or(ProjectionError::NoDatabase)?;
        let invalidation = self
            .members
            .remove
            .invalidation
            .as_deref()
            .ok_or(LifecycleError::Cache)?;
        let endpoint = user_id.and_then(|id| {
            let tier = self.state.shared.auth_cache.tier(id);
            let attached = tier
                .redis_cache
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            attached.as_ref().map(|cache| {
                Arc::new(RedisAuthPubSub {
                    cache: Arc::clone(cache),
                })
            })
        });
        Ok(Session {
            service: self,
            store,
            invalidation,
            endpoint,
        })
    }

    fn respond(&self, result: Result<User, LifecycleError>, status: StatusCode) -> Response {
        match result {
            Ok(user) => {
                let mut response = (status, Json(user)).into_response();
                set_scim_content_type(&mut response);
                response
            }
            Err(error) => error.response(&self.state, status),
        }
    }
}

async fn post_user(State(service): State<Arc<Service>>, body: Bytes) -> Response {
    let user = match validation::decode(&body) {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let result = async {
        let session = service.session(None)?;
        Box::pin(session.provision(&user)).await
    }
    .await;
    service.respond(result, StatusCode::CREATED)
}

async fn put_user(
    State(service): State<Arc<Service>>,
    Path(user_id): Path<String>,
    body: Bytes,
) -> Response {
    let user = match validation::decode(&body) {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let result = async {
        let session = service.session(Some(&user_id))?;
        Box::pin(session.replace(&user_id, &user)).await
    }
    .await;
    service.respond(result, StatusCode::OK)
}

async fn delete_user(State(service): State<Arc<Service>>, Path(user_id): Path<String>) -> Response {
    let session = match service.session(Some(&user_id)) {
        Ok(session) => session,
        Err(error) => return error.response(&service.state, StatusCode::NO_CONTENT),
    };
    let store = session.store;
    let deletion = ScimUserDeletion {
        lookups: ScimLookups { store },
        members: &service.members,
        keys: &PostgresScimKeyRows { store },
        key_eviction: &AuthStoreKeyEviction {
            invalidation: session.invalidation,
        },
        references: &PostgresScimUserReferences { store },
        eviction: session.invalidation,
        tasks: &service.publish,
        endpoint: session.endpoint.as_ref(),
    };
    match Box::pin(deletion.delete_user(&user_id)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error::deletion(&service.state, &error),
    }
}
