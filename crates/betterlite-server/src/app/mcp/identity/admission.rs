mod policy;
mod tests;
use super::{Callers, Gateway};
use crate::auth::auth_errors::raised_exception;
use crate::auth::auth_identity::StageFailure;
use crate::auth::failures::stage_failure_response;
use crate::virtual_key_auth::{Denied, authorize};
use async_trait::async_trait;
use axum::body::to_bytes;
use betterlite_auth::admitted_user::{AdmittedUserReload, ReadFault, UserReads};
use betterlite_auth::auth_headers::credential::SECURITY_KEY_HEADERS;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_key_lookup::{error::KeyLookupError, permission::KeyPermissionLookup};
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionSource, PermissionError, PermissionStores, get_object_permission,
};
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::error::UserLookupError as LookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::database_availability::{
    chain::Chain,
    message::{TRANSIENT_MESSAGE, database_unavailable_message},
};
use betterlite_db::{
    budget_permission_rows::LiteLLMObjectPermissionTable as Grant,
    identity_rows::user::LiteLLMUserTable as User,
};
use betterlite_http::proxy::outbound::text_headers;
use betterlite_server_mcp::mcp::live_admission::{
    AdmissionRequest, LiveAdmission, LiveAdmissionSettings, gate_rejection::GateRejection,
    live_store::LiveAdmittedKeyStore,
};
use betterlite_server_mcp::mcp::request_admission::{
    Admitted, AuthFailure, KeyAuthenticator, McpRequest, RequestAdmission, RequestAdmissionError,
    RequestAdmissionSettings,
};
use http::{HeaderName, HeaderValue, header};
use std::sync::Arc;
#[derive(Clone)]
pub struct Users {
    pub(super) lookup: Arc<UserLookup>,
    pub(super) teams: Arc<TeamLookup>,
}
#[async_trait]
impl KeyPermissionLookup for Users {
    async fn permission(
        &self,
        object_permission_id: &str,
        check_db_only: bool,
    ) -> Result<Option<Grant>, PermissionError> {
        let stores = self.teams.database.as_ref().map(|db| PermissionStores {
            normal: db.permission_reader.as_ref(),
            writer: db.permission_writer.as_ref(),
        });
        let source = ObjectPermissionSource {
            cache: self.teams.permission_cache.as_ref(),
            stores,
        };
        get_object_permission(&source, object_permission_id, check_db_only).await
    }
}
impl UserReads for Users {
    fn has_database(&self) -> bool {
        self.lookup.store.is_some()
    }
    async fn user_by_id(&self, user_id: &str, fresh: bool) -> Result<Option<User>, ReadFault> {
        let request = UserLookupRequest {
            user_id: Some(user_id),
            check_db_only: Some(fresh),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
        };
        self.lookup.get_user_object(request).await.map_err(|error| {
            if matches!(error, LookupError::Unavailable(_)) {
                ReadFault::DatabaseUnavailable {
                    message: TRANSIENT_MESSAGE.to_owned(),
                }
            } else {
                ReadFault::Refused
            }
        })
    }
    async fn object_permission(
        &self,
        object_permission_id: &str,
        fresh: bool,
    ) -> Result<Option<Grant>, ReadFault> {
        self.permission(object_permission_id, fresh)
            .await
            .map_err(|error| read_fault(&error))
    }
}
fn read_fault(error: &PermissionError) -> ReadFault {
    let Some(fault) = error.database_fault() else {
        return ReadFault::Refused;
    };
    let chain = Chain::from_error(&fault);
    if chain.find_outage().is_some() {
        ReadFault::DatabaseUnavailable {
            message: database_unavailable_message(&chain),
        }
    } else {
        ReadFault::Refused
    }
}
#[async_trait]
impl UiSessionTeams for Users {
    fn has_database(&self) -> bool {
        UserReads::has_database(self)
    }
    async fn user_teams(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<Vec<String>>, LookupError> {
        self.lookup.user_teams(user_id, fresh).await
    }
}
async fn rejection(denied: Denied) -> AuthFailure {
    let failure = denied.failure.as_deref();
    let exception = if let Some(StageFailure::AuthAdmission(error)) = failure {
        Some(error.as_ref().clone())
    } else {
        failure.and_then(raised_exception)
    };
    if let Some(error) = exception {
        if let Some(StageFailure::ResolvedKey(key)) = failure
            && let Some(status) = key.source.marker_facts().status_code
        {
            return AuthFailure::Http {
                status,
                detail: JsonValue::String(error.message),
                headers: Vec::new(),
            };
        }
        return AuthFailure::Proxy {
            code: Some(error.code),
            message: error.message,
        };
    }
    if matches!(failure, Some(StageFailure::Unhandled)) {
        return AuthFailure::Unclassified("MCP authentication failed".to_owned());
    }
    let (parts, body) = denied.response.into_parts();
    let bytes = to_bytes(body, ApiLimits::default().max_json_bytes).await;
    let text = bytes
        .as_deref()
        .ok()
        .and_then(|data| str::from_utf8(data).ok());
    let detail = text.map_or(JsonValue::Null, |value| {
        serde_json::from_str(value).unwrap_or_else(|_| JsonValue::String(value.to_owned()))
    });
    AuthFailure::Http {
        status: parts.status.as_u16(),
        detail,
        headers: text_headers(&parts.headers),
    }
}
impl KeyAuthenticator for Gateway {
    async fn authenticate(
        &self,
        api_key: &str,
        request: &AdmissionRequest,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let unavailable = || AuthFailure::Unclassified("MCP authentication unavailable".to_owned());
        let state = self.server().ok_or_else(unavailable)?;
        let mut keyed = policy::http_request(&state, request).ok_or_else(unavailable)?;
        let headers = keyed.headers_mut();
        for name in SECURITY_KEY_HEADERS {
            headers.remove(name);
        }
        let key = HeaderValue::from_str(api_key)
            .map_err(|error| AuthFailure::Unclassified(error.to_string()))?;
        if let Some(name) = &state.config.sections.auth_headers.custom_key_header_name {
            let custom = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| AuthFailure::Unclassified(error.to_string()))?;
            headers.insert(custom, key.clone());
        }
        headers.insert(header::AUTHORIZATION, key);
        let master = state.config.general_settings.master_key.clone();
        let check = authorize(state, master, keyed, stage_failure_response);
        match Box::pin(check).await {
            Ok(checked) => checked
                .extensions()
                .get::<UserAPIKeyAuth>()
                .cloned()
                .ok_or_else(unavailable),
            Err(denied) => Err(rejection(denied).await),
        }
    }
}
impl Callers {
    pub async fn admit_mcp_request(
        &self,
        req: McpRequest<'_>,
    ) -> Result<Admitted, RequestAdmissionError<KeyLookupError, GateRejection>> {
        let gateway = &self.writes.checks;
        let unavailable = || AuthFailure::Unclassified("MCP admission unavailable".to_owned());
        let state = gateway.server().ok_or_else(unavailable)?;
        // The live gates supply the reloaded key to run_checks. Only the request facts are available before admission.
        let seed =
            constructed_identity(None, None, None).map_err(RequestAdmissionError::Anonymous)?;
        let policy = policy::Policy::new(&state, &req.admission, &seed).ok_or_else(unavailable)?;
        let subjects = &self.bridge.subjects.store;
        let live = LiveAdmission {
            store: LiveAdmittedKeyStore {
                keys: &subjects.key_lookups,
                users: &subjects.user_lookup,
                database: subjects.database.as_deref(),
                clock: SystemClock,
            },
            gates: policy.gates(),
            settings: LiveAdmissionSettings {
                master_key: self.live.master_key.clone(),
                admin_name: self.live.admin_name.clone(),
            },
        };
        let admission = RequestAdmission {
            settings: RequestAdmissionSettings {
                master_key: self.request.master_key.clone(),
                signing: self.request.signing.clone(),
                client_side_auth_header_name: self.request.client_side_auth_header_name.clone(),
            },
            authenticator: gateway.clone(),
            live,
            users: AdmittedUserReload {
                users: self.users.clone(),
                team_limits: self.sources.as_ref().clone(),
            },
            derived_keys: Arc::clone(&self.bridge.settings.derived_keys),
        };
        Box::pin(admission.admit_mcp_request(req)).await
    }
}
