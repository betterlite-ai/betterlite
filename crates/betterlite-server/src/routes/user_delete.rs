mod engine;
mod request;
mod respond;
mod tests;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_events::audit::KeyEventAudit;
use betterlite_server_management::management_effects::data::ManagementData;
use betterlite_server_management::user_bulk_delete::invalidation::AuthBatchInvalidation;
use betterlite_server_management::user_delete::audit::SinkUserAudit;
use betterlite_server_management::user_delete::error::{UserDeleteError, UserDeleteRejection};
use betterlite_server_management::user_delete::postgres::PostgresUserDelete;
use betterlite_server_management::user_delete::request::DeleteUserRequest;
use betterlite_server_management::user_delete::service::UserDelete;

use self::engine::Engine;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/user/delete", post(delete_users))
        .with_state(Arc::new(engine::build(state)))
}

fn source_key_of(
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
) -> Option<SourceKey> {
    if let Some(Extension(context)) = caller {
        return Some(context.principal.source_key);
    }
    let Extension(resolved) = token?;
    Some(SourceKey(Some(resolved)))
}

async fn delete_users(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match request::decode(body.as_ref()) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let presented = source_key.0;
    let auth = match default_management_auth(presented.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            tracing::error!(error = %error, "the user delete caller cannot be read");
            return respond::internal_error();
        }
    };
    let wiring = match wiring(&engine) {
        Ok(wiring) => wiring,
        Err(response) => return *response,
    };
    let changed_by = headers
        .get("litellm-changed-by")
        .and_then(|value| value.to_str().ok());
    match call_service(wiring, &request, (&auth, presented.as_ref()), changed_by).await {
        Ok(count) => Json(count).into_response(),
        Err(error) => respond::respond_error(&error),
    }
}

#[derive(Clone, Copy)]
struct Wiring<'engine> {
    store: &'engine PostgresStore,
    jwt: &'engine dyn JwtMappingSource,
    invalidation: &'engine AuthInvalidation,
    audit: &'engine SinkUserAudit,
    key_audit: &'engine KeyEventAudit,
}

fn wiring(engine: &Engine) -> Result<Wiring<'_>, Box<Response>> {
    let Some(store) = engine.store.as_deref() else {
        return Err(Box::new(respond::rejection_response(
            &UserDeleteRejection::NoDatabase,
        )));
    };
    let Some(jwt) = engine.jwt.as_deref() else {
        return Err(Box::new(respond::rejection_response(
            &UserDeleteRejection::NoDatabase,
        )));
    };
    let Some(invalidation) = engine.invalidation.as_ref() else {
        tracing::error!("the user delete route has no cache invalidation to evict with");
        return Err(Box::new(respond::internal_error()));
    };
    let Some(audit) = engine.user_audit.as_deref() else {
        tracing::error!("the user delete route has no audit sink to record with");
        return Err(Box::new(respond::internal_error()));
    };
    let Some(key_audit) = engine.key_audit.as_deref() else {
        tracing::error!("the user delete route has no key audit sink to record with");
        return Err(Box::new(respond::internal_error()));
    };
    Ok(Wiring {
        store,
        jwt,
        invalidation,
        audit,
        key_audit,
    })
}

fn management_call<'call>(
    data: &'call ManagementData<'call>,
    source_key: Option<&'call UserAPIKeyAuth>,
) -> ManagementCall<'call> {
    ManagementCall {
        function_name: "delete_user",
        request_kwargs: JsonObject::new(),
        data: Some(data),
        user_api_key_dict: source_key,
        parent_otel_span: None,
        http_request: None,
    }
}

async fn call_service(
    wiring: Wiring<'_>,
    request: &DeleteUserRequest,
    caller: (&UserAPIKeyAuth, Option<&UserAPIKeyAuth>),
    litellm_changed_by: Option<&str>,
) -> Result<u64, UserDeleteError> {
    let (auth, source_key) = caller;
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let data = ManagementData::DeleteUsers(&request.user_ids);
    let call = management_call(&data, source_key);
    let session = PostgresUserDelete {
        store: Some(wiring.store),
    };
    let invalidation = AuthBatchInvalidation {
        invalidation: wiring.invalidation,
    };
    let service = UserDelete {
        session: &session,
        invalidation: &invalidation,
        jwt: wiring.jwt,
        audit: wiring.audit,
        key_audit: wiring.key_audit,
    };
    let future = async move {
        service
            .delete_users(Some(&request.user_ids), auth, litellm_changed_by)
            .await
            .map_err(|error| ManagementFailure {
                exception: respond::facts(&error),
                error,
            })
    };
    Box::pin(management_endpoint_wrapper(call, deps, future)).await
}
