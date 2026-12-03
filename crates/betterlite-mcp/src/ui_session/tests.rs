#![cfg(test)]
use super::{SessionReadError, SessionReads, UiSession};
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use crate::auth::object_permission_hydration::record::McpAuth;
use crate::tool_access::ToolReads;
use crate::tool_access::tests::support::{Reads, access};
use crate::tool_access::tests::tools::Tools;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use std::future::ready;

#[async_trait::async_trait]
impl UiSessionTeams for Reads {
    fn has_database(&self) -> bool {
        self.0.lock().unwrap().database
    }
    async fn user_teams(
        &self,
        _user: &str,
        _fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        Ok(Some(self.0.lock().unwrap().roster.clone()))
    }
}
impl SessionReads for Tools {
    fn key_object_permission_hydrated(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, SessionReadError>> + Send {
        self.calls.lock().unwrap().push("own".to_owned());
        if self.fault == Some("own") {
            return ready(Err(SessionReadError::Failed("own".to_owned())));
        }
        ready(Ok(McpAuth::from_auth(auth).unwrap().object_permission))
    }
    async fn team_object_permission(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<ObjectPermission>, SessionReadError> {
        ToolReads::team_object_permission(self, auth)
            .await
            .map_err(|error| SessionReadError::Failed(error.to_string()))
    }
}
pub(crate) fn session() -> UiSession<Reads, Reads, Reads, Reads, Reads, Tools, Reads> {
    UiSession {
        access: access(),
        reads: Tools::default(),
        teams: Reads::default(),
    }
}
