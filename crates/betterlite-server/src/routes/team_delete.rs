mod engine;
mod request;
mod respond;
mod tests;
use self::engine::Engine;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;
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
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_models::model_registration::JsonObject;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::key_archive::clock::SystemArchiveClock;
use betterlite_server_management::member_request_contracts::team::DeleteTeamRequest;
use betterlite_server_management::team_delete::audit::SinkTeamDeleteAudit;
use betterlite_server_management::team_delete::cache::{AuthTeamDeleteCache, MappedJwtCacheKeys};
use betterlite_server_management::team_delete::error::{TeamDeleteError, TeamDeleteRejection};
use betterlite_server_management::team_delete::models::PostgresModelDeletion;
use betterlite_server_management::team_delete::postgres::PostgresTeamDelete;
use betterlite_server_management::team_delete::service::{TeamDelete, TeamDeleteResult};
use std::sync::Arc;
static ARCHIVE_CLOCK: SystemArchiveClock = SystemArchiveClock;
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/team/delete", post(delete_teams))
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
async fn delete_teams(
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
            tracing::error!(error = %error, "the team delete caller cannot be read");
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
    match call_service(
        &engine,
        wiring,
        &request,
        (&auth, presented.as_ref()),
        changed_by,
    )
    .await
    {
        Ok(result) => Json(result).into_response(),
        Err(error) => respond::respond_error(&error),
    }
}
#[derive(Clone, Copy)]
struct Wiring<'engine> {
    stores: &'engine RoutedStores,
    access: &'engine TeamAccess,
    jwt: &'engine dyn JwtMappingSource,
    invalidation: &'engine AuthInvalidation,
    audit: &'engine SinkTeamDeleteAudit,
}
fn wiring(engine: &Engine) -> Result<Wiring<'_>, Box<Response>> {
    let Some(stores) = engine.stores.as_ref() else {
        return Err(Box::new(respond::rejection_response(
            &TeamDeleteRejection::NoDatabase,
        )));
    };
    let Some(access) = engine.access.as_ref() else {
        tracing::error!("the team delete route has no user lookup to authorize with");
        return Err(Box::new(respond::internal_error()));
    };
    let Some(jwt) = engine.jwt.as_deref() else {
        return Err(Box::new(respond::rejection_response(
            &TeamDeleteRejection::NoDatabase,
        )));
    };
    let Some(invalidation) = engine.invalidation.as_deref() else {
        return Err(Box::new(respond::internal_error()));
    };
    let Some(audit) = engine.audit.as_deref() else {
        tracing::error!("the team delete route has no audit stack to record with");
        return Err(Box::new(respond::internal_error()));
    };
    Ok(Wiring {
        stores,
        access,
        jwt,
        invalidation,
        audit,
    })
}
struct Deletion<'engine> {
    session: PostgresTeamDelete<'engine>,
    models: PostgresModelDeletion<'engine>,
    cache: AuthTeamDeleteCache<'engine>,
    jwt: MappedJwtCacheKeys<'engine>,
}
impl<'engine> Deletion<'engine> {
    fn new(engine: &'engine Engine, wiring: Wiring<'engine>) -> Self {
        Self {
            session: PostgresTeamDelete {
                store: &wiring.stores.writer,
                cache: wiring.invalidation,
                clock: &ARCHIVE_CLOCK,
                timeout: engine.timeout,
            },
            models: PostgresModelDeletion {
                stores: wiring.stores,
                cache: engine.usage_redis.as_deref(),
                lock: &engine.reconcile_lock,
                eviction: engine.eviction.as_ref(),
            },
            cache: AuthTeamDeleteCache {
                invalidation: wiring.invalidation,
                inflight: &engine.inflight,
            },
            jwt: MappedJwtCacheKeys { source: wiring.jwt },
        }
    }
}
fn service_for<'deps>(
    engine: &'deps Engine,
    wiring: Wiring<'deps>,
    deletion: &'deps Deletion<'deps>,
) -> TeamDelete<'deps, NoOpMetric> {
    TeamDelete {
        tables: &deletion.session,
        models: &deletion.models,
        access: wiring.access,
        jwt: &deletion.jwt,
        audit: wiring.audit,
        cache: &deletion.cache,
        gauge: Some(&engine.gauge),
        labels: LabelSource::Values {
            settings: &engine.labels,
            end_user_settings: EndUserCostTrackingSettings::default(),
        },
        clock: &ARCHIVE_CLOCK,
    }
}
async fn call_service(
    engine: &Engine,
    wiring: Wiring<'_>,
    request: &DeleteTeamRequest,
    caller: (&UserAPIKeyAuth, Option<&UserAPIKeyAuth>),
    litellm_changed_by: Option<&str>,
) -> Result<TeamDeleteResult, TeamDeleteError> {
    let (auth, source_key) = caller;
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let call = ManagementCall {
        function_name: "team_delete",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key,
        parent_otel_span: None,
        http_request: None,
    };
    let deletion = Deletion::new(engine, wiring);
    let service = service_for(engine, wiring, &deletion);
    let future = async move {
        service
            .delete_teams(&request.team_ids, auth, litellm_changed_by)
            .await
            .map_err(|error| ManagementFailure {
                exception: respond::facts(&error),
                error,
            })
    };
    Box::pin(management_endpoint_wrapper(call, deps, future)).await
}
