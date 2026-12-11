use super::error::RouteError;
use crate::routes::team_member_writes::{NativeEnrollment, enrollment_error};
use async_trait::async_trait;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use betterlite_server_management::user_fields::membership::{
    TeamAddCall, TeamAddError, TeamMemberAdder,
};
use betterlite_server_management::user_management::{error::CreateError, fields::Fields};
use std::sync::{Mutex, PoisonError};

// B790's port classifies duplicate errors by type and message. Keep the complete native
// exception beside that projection for this request, so a propagated failure loses no fields.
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
