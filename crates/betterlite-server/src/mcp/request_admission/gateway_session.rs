use std::error::Error;

use betterlite_auth::admitted_user::{AdmittedUserReload, TeamLimits, UserReads};
// ast-grep-ignore: no-long-names - B10126's setter, named by the task
use betterlite_auth::admitted_user::with_session_resource_server_id;
use betterlite_auth::auth_errors::conversion::AuthFailure as GateAuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::session_credentials::{SessionBearerResult, resolve_session_bearer};
use betterlite_mcp::types::SessionPrincipal;

use super::{
    ArmContext, KeyAuthenticator, RequestAdmission, RequestAdmissionError, SIGNING_INVALID,
    required_master_key,
};
use crate::mcp::admission_fallback::challenge::gateway_dcr_challenge;
use crate::mcp::admission_fallback::targets::TargetQuery;
use crate::mcp::live_admission::envelope_match::{
    is_auth_admission_code, is_auth_admission_status,
};
use crate::mcp::live_admission::live_gates::mapping::GateRejection;
use crate::mcp::live_admission::live_policy::map_gate_failure;
use crate::mcp::live_admission::{AdmissionGates, AdmissionRejection, AdmittedKeyStore};

mod tests;

impl<A, K, G, U, T> RequestAdmission<A, K, G, U, T>
where
    A: KeyAuthenticator,
    K: AdmittedKeyStore,
    G: AdmissionGates,
    G::Rejection: GateStatus,
    U: UserReads,
    T: TeamLimits,
{
    // _admit_gateway_session: master_key, the pre-DB gates, the session keys, then the bearer
    pub async fn admit_gateway_session(
        &self,
        ctx: &ArmContext<'_>,
        authorization_value: &str,
    ) -> Result<UserAPIKeyAuth, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        let master_key = required_master_key(&self.settings)?;
        self.live
            .gates
            .pre_db_read_checks(&ctx.admission)
            .await
            .map_err(|failure| RequestAdmissionError::Live(map_gate_failure(failure)))?;
        let keys = self
            .derived_keys
            .session(master_key, &self.settings.signing)
            .await
            .map_err(|error| {
                tracing::error!("mcp gateway session admission rejected: {error}");
                RequestAdmissionError::Http {
                    status: 500,
                    detail: JsonValue::String(SIGNING_INVALID.to_owned()),
                }
            })?;
        match resolve_session_bearer(authorization_value, &keys, self.live.store.now()) {
            SessionBearerResult::SessionBearerAdmitted { principal, .. } => {
                self.admitted_session(ctx, &principal).await
            }
            SessionBearerResult::SessionBearerInvalid { .. }
            | SessionBearerResult::NotSessionBearer => Err(session_challenge_error(ctx).await),
        }
    }

    // A 401 from the reload or the live policy becomes the invalid_token challenge; 503 passes
    async fn admitted_session(
        &self,
        ctx: &ArmContext<'_>,
        principal: &SessionPrincipal,
    ) -> Result<UserAPIKeyAuth, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        let admitted = match self.users.reload(&principal.user_id, false).await {
            Ok(admitted) => admitted,
            Err(error) if is_auth_admission_status(error.status()) => {
                return Err(session_challenge_error(ctx).await);
            }
            Err(error) => return Err(RequestAdmissionError::Reload(error)),
        };
        let resource_server_id = principal.resource_server_id.clone();
        // ast-grep-ignore: no-long-names - B10126's setter, named by the task
        let mut admitted = with_session_resource_server_id(admitted, resource_server_id);
        if let Err(error) = self
            .live
            .enforce_live_policy(&mut admitted, &ctx.admission)
            .await
        {
            if rejection_is_401(&error) {
                return Err(session_challenge_error(ctx).await);
            }
            return Err(RequestAdmissionError::Live(error));
        }
        Ok(admitted)
    }
}

// _gateway_dcr_challenge(request, route, mcp_servers, invalid_token=True) as an admission error
async fn session_challenge_error<K, G>(ctx: &ArmContext<'_>) -> RequestAdmissionError<K, G>
where
    K: Error + 'static,
    G: Error + 'static,
{
    let guard = ctx.registry.read().await;
    let query = TargetQuery {
        registry: &guard,
        route: ctx.route,
        header_servers: ctx.mcp_servers.as_deref(),
        client_ip: ctx.client_ip,
    };
    let challenge = gateway_dcr_challenge(&ctx.challenge, &query, true);
    RequestAdmissionError::Challenge(challenge)
}

// The live gates wrap a refused credential in a GateRejection, whose status the generic hides
pub trait GateStatus {
    fn is_auth_admission_failure(&self) -> bool;
}

impl GateStatus for GateRejection {
    fn is_auth_admission_failure(&self) -> bool {
        match self {
            // _admit_gateway_session's `except HTTPException as e: if e.status_code == 401`
            Self::Auth(failure) => match failure.as_ref() {
                GateAuthFailure::Http { status_code, .. }
                | GateAuthFailure::ModelAccessDenied { status_code, .. } => {
                    is_auth_admission_status(*status_code)
                }
                GateAuthFailure::Proxy { exception, .. } => {
                    is_auth_admission_code(Some(exception.code.as_str()))
                }
                GateAuthFailure::BudgetExceeded { .. }
                | GateAuthFailure::Database(_)
                | GateAuthFailure::Other { .. } => false,
            },
            Self::Body(_) => false,
        }
    }
}

fn rejection_is_401<K, G>(rejection: &AdmissionRejection<K, G>) -> bool
where
    G: GateStatus,
{
    match rejection {
        AdmissionRejection::Http { status, .. } => is_auth_admission_status(*status),
        AdmissionRejection::Gate(error) => error.is_auth_admission_failure(),
        AdmissionRejection::Subject(_) | AdmissionRejection::KeyRead(_) => false,
    }
}
