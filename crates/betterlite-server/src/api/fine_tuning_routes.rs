pub mod body;
pub mod ports;

mod flow;
mod reply;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Path, Request, State};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use self::flow::{Caller, Start};
use self::ports::TuningState;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::key::PreCallKey;

pub const JOBS_PATH: &str = "/fine_tuning/jobs";
pub const V1_JOBS_PATH: &str = "/v1/fine_tuning/jobs";
pub const JOB_PATH: &str = "/fine_tuning/jobs/{*fine_tuning_job_id}";
pub const V1_JOB_PATH: &str = "/v1/fine_tuning/jobs/{*fine_tuning_job_id}";

pub fn routes<K>(state: Arc<TuningState<K>>) -> Router
where
    K: PreCallKey + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(JOBS_PATH, get(list_jobs::<K>).post(create_job::<K>))
        .route(V1_JOBS_PATH, get(list_jobs::<K>).post(create_job::<K>))
        .route(JOB_PATH, get(retrieve_job::<K>))
        .route(V1_JOB_PATH, get(retrieve_job::<K>))
        .with_state(state)
}

async fn create_job<K>(
    State(state): State<Arc<TuningState<K>>>,
    Extension(key): Extension<K>,
    request: Request,
) -> Response
where
    K: PreCallKey + Clone + Send + Sync + 'static,
{
    let Some((principal, auth)) = authorize(&request) else {
        return reply::unauthenticated();
    };
    let caller = Caller {
        principal: &principal,
        auth: &auth,
    };
    let (parts, body) = request.into_parts();
    flow::create::run(Start {
        state: state.as_ref(),
        caller: &caller,
        key: &key,
        parts: &parts,
        body,
    })
    .await
}

async fn retrieve_job<K>(
    State(state): State<Arc<TuningState<K>>>,
    Extension(key): Extension<K>,
    Path(job_id): Path<String>,
    request: Request,
) -> Response
where
    K: PreCallKey + Clone + Send + Sync + 'static,
{
    let Some((principal, auth)) = authorize(&request) else {
        return reply::unauthenticated();
    };
    let caller = Caller {
        principal: &principal,
        auth: &auth,
    };
    let (parts, body) = request.into_parts();
    flow::retrieve::run(
        Start {
            state: state.as_ref(),
            caller: &caller,
            key: &key,
            parts: &parts,
            body,
        },
        &job_id,
    )
    .await
}

async fn list_jobs<K>(
    State(state): State<Arc<TuningState<K>>>,
    Extension(key): Extension<K>,
    request: Request,
) -> Response
where
    K: PreCallKey + Clone + Send + Sync + 'static,
{
    let Some((principal, auth)) = authorize(&request) else {
        return reply::unauthenticated();
    };
    let caller = Caller {
        principal: &principal,
        auth: &auth,
    };
    let (parts, body) = request.into_parts();
    flow::list::run(Start {
        state: state.as_ref(),
        caller: &caller,
        key: &key,
        parts: &parts,
        body,
    })
    .await
}

fn authorize(request: &Request) -> Option<(Principal, UserAPIKeyAuth)> {
    let identity = request.extensions().get::<AuthContext>().cloned()?;
    let auth = default_management_auth(identity.principal.source_key.0.as_ref()).ok()?;
    Some((identity.principal, auth))
}
