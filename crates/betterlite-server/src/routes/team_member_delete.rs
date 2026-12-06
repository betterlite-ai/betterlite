mod engine;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::key_archive::clock::SystemArchiveClock;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::member_request_contracts::members::TeamMemberDeleteRequest;
use betterlite_server_management::team_member_delete::audit::{
    DeletedKeyAudit, KeyEventDeletedAudit,
};
use betterlite_server_management::team_member_delete::error::{
    FailureStatus, MemberDeleteError, MemberDeleteRejection,
};
use betterlite_server_management::team_member_delete::membership::MembershipAudit;
use betterlite_server_management::team_member_delete::postgres::PostgresMemberDelete;
use betterlite_server_management::team_member_delete::request::MemberDeleteInput;
use betterlite_server_management::team_member_delete::service::{
    TeamMemberDelete, TeamMemberDeleteResult,
};
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::{json_error, unauthenticated};
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, SystemClock, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

use self::engine::Engine;

const TEAM_MEMBER_DELETE_PATH: &str = "/team/member_delete";
const FUNCTION_NAME: &str = "team_member_delete";

static ARCHIVE_CLOCK: SystemArchiveClock = SystemArchiveClock;

#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(TEAM_MEMBER_DELETE_PATH, post(delete_member))
        .with_state(Arc::new(engine::build(state)))
}

struct PreparedCall {
    input: MemberDeleteInput,
    auth: UserAPIKeyAuth,
    source_key: Option<UserAPIKeyAuth>,
}

#[derive(Clone, Copy)]
struct Wiring<'engine> {
    store: &'engine PostgresStore,
    access: &'engine TeamAccess,
    jwt: &'engine dyn JwtMappingSource,
    invalidation: &'engine AuthInvalidation,
}

async fn delete_member(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let prepared = match prepare(context, &body) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let wiring = match wiring(&engine) {
        Ok(wiring) => wiring,
        Err(response) => return response,
    };
    match call_service(&engine, wiring, &prepared).await {
        Ok(result) => Json(result.team).into_response(),
        Err(error) => respond_error(&error),
    }
}

fn prepare(context: AuthContext, body: &[u8]) -> Result<PreparedCall, Response> {
    let request = match serde_json::from_slice::<Json>(body)
        .map_err(MemberContractError::from)
        .and_then(|value| TeamMemberDeleteRequest::from_value(&value))
    {
        Ok(request) => request,
        Err(error) => return Err(unprocessable(&error)),
    };
    let source_key = context.principal.source_key.0;
    let auth = match default_management_auth(source_key.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            tracing::error!(error = %error, "the team member delete caller cannot be read");
            return Err(internal_error());
        }
    };
    Ok(PreparedCall {
        input: MemberDeleteInput {
            team_id: Some(request.team_id),
            user_id: request.user_id,
            user_email: request.user_email,
        },
        auth,
        source_key,
    })
}

fn wiring(engine: &Engine) -> Result<Wiring<'_>, Response> {
    let Some(store) = engine.store.as_deref() else {
        return Err(rejection_response(&MemberDeleteRejection::NoDatabase));
    };
    let Some(access) = engine.access.as_ref() else {
        tracing::error!("the team member delete route has no user lookup to authorize with");
        return Err(internal_error());
    };
    let Some(invalidation) = engine.invalidation.as_ref() else {
        return Err(internal_error());
    };
    let Some(jwt) = engine.jwt.as_deref() else {
        return Err(rejection_response(&MemberDeleteRejection::NoDatabase));
    };
    Ok(Wiring {
        store,
        access,
        jwt,
        invalidation,
    })
}

async fn call_service(
    engine: &Engine,
    wiring: Wiring<'_>,
    prepared: &PreparedCall,
) -> Result<TeamMemberDeleteResult, MemberDeleteError> {
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, &prepared.auth);
    let call = ManagementCall {
        function_name: FUNCTION_NAME,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: prepared.source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let session = PostgresMemberDelete {
        store: wiring.store,
        clock: &ARCHIVE_CLOCK,
        timeout: engine.timeout,
    };
    let wrapped = management_endpoint_wrapper(call, deps, async move {
        let service = service_for(
            engine,
            &session,
            wiring.access,
            wiring.jwt,
            wiring.invalidation,
        );
        service
            .delete_member(&prepared.input, &prepared.auth)
            .await
            .map_err(|error| ManagementFailure {
                exception: facts(&error),
                error,
            })
    });
    Box::pin(wrapped).await
}

fn service_for<'deps>(
    engine: &'deps Engine,
    session: &'deps PostgresMemberDelete<'deps>,
    access: &'deps TeamAccess,
    jwt: &'deps dyn JwtMappingSource,
    invalidation: &'deps AuthInvalidation,
) -> TeamMemberDelete<'deps, NoOpMetric> {
    let deleted_audit = engine.audit.as_ref().map(|audit| KeyEventDeletedAudit {
        audit: &audit.key_audit,
    });
    let audit: Option<&dyn DeletedKeyAudit> = deleted_audit
        .as_ref()
        .map(|audit| audit as &dyn DeletedKeyAudit);
    let membership = engine
        .audit
        .as_ref()
        .map(|audit| &audit.membership as &dyn MembershipAudit);
    TeamMemberDelete {
        session: Some(session),
        access,
        jwt,
        audit,
        membership_audit: membership,
        invalidation,
        inflight: &engine.inflight,
        gauge: Some(&engine.gauge),
        labels: LabelSource::Values {
            settings: &engine.labels,
            end_user_settings: EndUserCostTrackingSettings::default(),
        },
    }
}

fn unprocessable(error: &MemberContractError) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody {
            detail: error.to_string(),
        }),
    )
        .into_response()
}

fn respond_error(error: &MemberDeleteError) -> Response {
    match error {
        MemberDeleteError::Rejection(rejection) => rejection_response(rejection),
        other => {
            tracing::error!(error = %other, "the team member delete failed");
            internal_error()
        }
    }
}

fn rejection_response(rejection: &MemberDeleteRejection) -> Response {
    let status = match rejection.status() {
        FailureStatus::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        FailureStatus::BadRequest => StatusCode::BAD_REQUEST,
        FailureStatus::Forbidden => StatusCode::FORBIDDEN,
    };
    (
        status,
        Json(DetailBody {
            detail: ErrorDetail {
                error: rejection.to_string(),
            },
        }),
    )
        .into_response()
}

fn internal_error() -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal Server Error",
        "internal_server_error",
        "500",
    )
}

fn facts(error: &MemberDeleteError) -> ExceptionFacts {
    let (class_name, status) = match error {
        MemberDeleteError::Rejection(rejection) => {
            ("HTTPException", status_code(rejection.status()))
        }
        MemberDeleteError::Caller(_)
        | MemberDeleteError::Access(_)
        | MemberDeleteError::Team(_)
        | MemberDeleteError::Database(_)
        | MemberDeleteError::UserRecord(_)
        | MemberDeleteError::KeyRecord(_)
        | MemberDeleteError::Jwt(_)
        | MemberDeleteError::Archive(_)
        | MemberDeleteError::Audit(_)
        | MemberDeleteError::Membership(_)
        | MemberDeleteError::Encode(_)
        | MemberDeleteError::MissingRow
        | MemberDeleteError::Timeout { .. } => ("InternalServerError", 500),
    };
    ExceptionFacts {
        class_name: class_name.to_owned(),
        message: Some(error.to_string()),
        status_code: Some(status),
        ..ExceptionFacts::default()
    }
}

fn status_code(status: FailureStatus) -> u16 {
    match status {
        FailureStatus::Internal => 500,
        FailureStatus::BadRequest => 400,
        FailureStatus::Forbidden => 403,
    }
}
