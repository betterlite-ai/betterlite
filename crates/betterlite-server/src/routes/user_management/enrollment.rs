use super::error::RouteError;
use crate::routes::team_member_writes::{NativeEnrollment, enrollment_error};
use crate::state::creation_defaults::CreationDefaults;
use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::{DefaultTeamEnrollment, PortError};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_management::default_user_teams::enrollment::ConfiguredDefaultTeams;
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use betterlite_server_management::user_fields::membership::{
    TeamAddCall, TeamAddError, TeamMemberAdder,
};
use betterlite_server_management::user_management::{error::CreateError, fields::Fields};
use std::sync::{Arc, Mutex, PoisonError};

// Keep this request's full native exception beside B790's type/message projection.
pub(super) struct RequestEnrollment<'call> {
    pub(super) inner: &'call NativeEnrollment,
    pub(super) proxy: Mutex<Option<ProxyException>>,
}

#[async_trait]
impl TeamMemberAdder for RequestEnrollment<'_> {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        let result = self.inner.add_native(call).await;
        if let Err(MemberWriteError::Proxy(proxy)) = &result {
            *self.proxy.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(proxy.as_ref().clone());
        }
        result.map_err(enrollment_error)
    }
}

impl RequestEnrollment<'_> {
    pub(super) fn finish(
        &self,
        result: Result<Fields, CreateError<RouteError>>,
    ) -> Result<Fields, CreateError<RouteError>> {
        if matches!(&result, Err(CreateError::Team(TeamAddError::Proxy { .. })))
            && let Some(proxy) = self
                .proxy
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            return Err(CreateError::Effect(RouteError::Proxy(Box::new(proxy))));
        }
        result
    }
}

// check_if_default_team_set reads litellm.default_internal_user_params per upserted user, which a stored row sets
pub(super) struct StoredDefaultTeams {
    pub(super) defaults: Arc<CreationDefaults>,
    pub(super) adder: Arc<dyn TeamMemberAdder>,
}

#[async_trait]
impl DefaultTeamEnrollment for StoredDefaultTeams {
    async fn enroll(
        &self,
        user_id: &str,
        user_email: Option<&str>,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), PortError> {
        let current = ConfiguredDefaultTeams {
            settings: self.defaults.users().teams,
            adder: Arc::clone(&self.adder),
        };
        current.enroll(user_id, user_email, auth).await
    }
}
