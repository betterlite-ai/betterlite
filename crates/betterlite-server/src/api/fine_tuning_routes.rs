pub mod body;
pub mod ports;

mod flow;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use self::flow::{Caller, Start};
use self::ports::TuningState;
use crate::api::fine_tuning_reply;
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
        .route(JOBS_PATH, get(serve::<K>).post(serve::<K>))
        .route(V1_JOBS_PATH, get(serve::<K>).post(serve::<K>))
        .route(JOB_PATH, get(serve::<K>))
        .route(V1_JOB_PATH, get(serve::<K>))
        .with_state(state)
}

// the jobs collection takes GET list and POST create; a job id path takes GET retrieve
async fn serve<K>(
    State(state): State<Arc<TuningState<K>>>,
    Extension(key): Extension<K>,
    job_id: Option<Path<String>>,
    request: Request,
) -> Response
where
    K: PreCallKey + Clone + Send + Sync + 'static,
{
    let Some((principal, auth)) = authorize(&request) else {
        return fine_tuning_reply::unauthenticated();
    };
    let (parts, body) = request.into_parts();
    let method = parts.method.as_str();
    let caller = Caller {
        principal: &principal,
        auth: &auth,
    };
    let start = Start {
        state: state.as_ref(),
        caller: &caller,
        key: &key,
        parts: &parts,
        body,
    };
    match (method, job_id) {
        ("POST", _collection) => flow::create::run(start).await,
        ("GET" | "HEAD", Some(Path(path))) => flow::retrieve::run(start, &path).await,
        ("GET" | "HEAD", None) => flow::list::run(start).await,
        _other => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn authorize(request: &Request) -> Option<(Principal, UserAPIKeyAuth)> {
    let identity = request.extensions().get::<AuthContext>().cloned()?;
    let auth = default_management_auth(identity.principal.source_key.0.as_ref()).ok()?;
    Some((identity.principal, auth))
}
