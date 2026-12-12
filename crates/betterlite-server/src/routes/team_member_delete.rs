pub(crate) mod engine;
mod respond;
mod tests;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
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
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_models::decisions::Json as JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::key_archive::clock::SystemArchiveClock;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::member_request_contracts::members::TeamMemberDeleteRequest;
use betterlite_server_management::team_member_delete::audit::DeletedKeyAudit;
use betterlite_server_management::team_member_delete::error::{
    MemberDeleteError, MemberDeleteRejection,
};
use betterlite_server_management::team_member_delete::membership::MembershipAudit;
use betterlite_server_management::team_member_delete::postgres::PostgresMemberDelete;
use betterlite_server_management::team_member_delete::request::MemberDeleteInput;
use betterlite_server_management::team_member_delete::service::{
    TeamMemberDelete, TeamMemberDeleteResult,
};

use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

use self::engine::{AuditStack, Engine};
use self::respond::{facts, internal_error, rejection_response, respond_error, unprocessable};

const TEAM_MEMBER_DELETE_PATH: &str = "/team/member_delete";
const FUNCTION_NAME: &str = "team_member_delete";

static ARCHIVE_CLOCK: SystemArchiveClock = SystemArchiveClock;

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
    audit: &'engine AuditStack,
}

async fn delete_member(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let prepared = match prepare(source_key, &body) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let wiring = match wiring(&engine) {
        Ok(wiring) => wiring,
        Err(response) => return *response,
    };
    match call_service(&engine, wiring, &prepared).await {
        Ok(result) => Json(result.team).into_response(),
        Err(error) => respond_error(&error),
    }
}

// LiteLLM hands the endpoint the token its auth dependency resolved; the dev-mode token carries no user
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

fn prepare(source_key: SourceKey, body: &[u8]) -> Result<PreparedCall, Box<Response>> {
    let request = match serde_json::from_slice::<JsonValue>(body)
        .map_err(MemberContractError::from)
        .and_then(|value| TeamMemberDeleteRequest::from_value(&value))
    {
        Ok(request) => request,
        Err(error) => return Err(Box::new(unprocessable(&error))),
    };
    let presented = source_key.0;
    let auth = match default_management_auth(presented.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            tracing::error!(error = %error, "the team member delete caller cannot be read");
            return Err(Box::new(internal_error()));
        }
    };
    Ok(PreparedCall {
        input: MemberDeleteInput {
            team_id: Some(request.team_id),
            user_id: request.user_id,
            user_email: request.user_email,
        },
        auth,
        source_key: presented,
    })
}

fn wiring(engine: &Engine) -> Result<Wiring<'_>, Box<Response>> {
    let Some(store) = engine.store.as_deref() else {
        return Err(Box::new(rejection_response(
            &MemberDeleteRejection::NoDatabase,
        )));
    };
    let Some(access) = engine.access.as_ref() else {
        tracing::error!("the team member delete route has no user lookup to authorize with");
        return Err(Box::new(internal_error()));
    };
    let Some(invalidation) = engine.invalidation.as_deref() else {
        return Err(Box::new(internal_error()));
    };
    let Some(jwt) = engine.jwt.as_deref() else {
        return Err(Box::new(rejection_response(
            &MemberDeleteRejection::NoDatabase,
        )));
    };
    let Some(audit) = engine.audit.as_ref() else {
        tracing::error!("the team member delete route has no audit stack to record with");
        return Err(Box::new(internal_error()));
    };
    Ok(Wiring {
        store,
        access,
        jwt,
        invalidation,
        audit,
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
        let service = service_for(engine, &session, wiring);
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
    wiring: Wiring<'deps>,
) -> TeamMemberDelete<'deps, NoOpMetric> {
    let deleted_audit: &'deps dyn DeletedKeyAudit = &wiring.audit.key_audit;
    let membership: &'deps dyn MembershipAudit = &wiring.audit.membership;
    TeamMemberDelete {
        session: Some(session),
        access: wiring.access,
        jwt: wiring.jwt,
        audit: deleted_audit,
        membership_audit: membership,
        invalidation: wiring.invalidation,
        inflight: &engine.inflight,
        gauge: Some(&engine.gauge),
        labels: LabelSource::Values {
            settings: &engine.labels,
            end_user_settings: EndUserCostTrackingSettings::default(),
        },
    }
}

impl Engine {
    pub(crate) async fn remove_member(
        &self,
        input: &MemberDeleteInput,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), MemberDeleteError> {
        let store = self
            .store
            .as_deref()
            .ok_or(MemberDeleteRejection::NoDatabase)?;
        let wiring = Wiring {
            store,
            access: self.access.as_ref().ok_or(MemberDeleteError::MissingRow)?,
            jwt: self
                .jwt
                .as_deref()
                .ok_or(MemberDeleteRejection::NoDatabase)?,
            invalidation: self
                .invalidation
                .as_deref()
                .ok_or(MemberDeleteError::MissingRow)?,
            audit: self.audit.as_ref().ok_or(MemberDeleteError::MissingRow)?,
        };
        let prepared = PreparedCall {
            input: input.clone(),
            auth: auth.clone(),
            source_key: Some(auth.clone()),
        };
        call_service(self, wiring, &prepared).await?;
        Ok(())
    }
}
