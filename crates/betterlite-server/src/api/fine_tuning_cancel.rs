pub mod ports;

mod body;
mod flow;
mod reply;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Path, Request, State};
use axum::response::Response;
use axum::routing::post;

use self::flow::{Caller, Start};
use self::ports::CancelState;
use crate::api::fine_tuning_reply;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::key::PreCallKey;

pub const CANCEL_PATH: &str = "/fine_tuning/jobs/{*fine_tuning_job_id}";
pub const V1_CANCEL_PATH: &str = "/v1/fine_tuning/jobs/{*fine_tuning_job_id}";
const CANCEL_SUFFIX: &str = "/cancel";

pub fn routes<K>(state: Arc<CancelState<K>>) -> Router
where
    K: PreCallKey + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(CANCEL_PATH, post(cancel::<K>))
        .route(V1_CANCEL_PATH, post(cancel::<K>))
        .with_state(state)
}

async fn cancel<K>(
    State(state): State<Arc<CancelState<K>>>,
    Extension(key): Extension<K>,
    Path(rest): Path<String>,
    request: Request,
) -> Response
where
    K: PreCallKey + Clone + Send + Sync + 'static,
{
    let Some(job_id) = rest.strip_suffix(CANCEL_SUFFIX) else {
        return reply::method_not_allowed();
    };
    let Some(identity) = request.extensions().get::<AuthContext>().cloned() else {
        return fine_tuning_reply::unauthenticated();
    };
    let Some(source_key) = identity.principal.source_key.0.as_ref() else {
        return fine_tuning_reply::unauthenticated();
    };
    let Ok(auth) = default_management_auth(Some(source_key)) else {
        return fine_tuning_reply::unauthenticated();
    };
    let caller = Caller {
        principal: &identity.principal,
        auth: &auth,
    };
    let (parts, body) = request.into_parts();
    flow::run(Start {
        state: state.as_ref(),
        caller: &caller,
        key: &key,
        parts: &parts,
        body,
        job_id,
    })
    .await
}
