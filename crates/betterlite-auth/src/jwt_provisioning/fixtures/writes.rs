use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth_user_lookup::cache::{UserCache, UserCacheError};
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::user_roles::UserRole;

use super::{Log, record};
use crate::jwt_provisioning::error::ProvisioningError;
use crate::jwt_provisioning::ports::ProvisioningWrites;

// The two writes and the roster patch, each recorded; a scripted error is raised once.
pub struct RecordingWrites {
    log: Log,
    add_error: Mutex<Option<ProvisioningError>>,
    role_error: Mutex<Option<ProvisioningError>>,
}

impl RecordingWrites {
    #[must_use]
    pub fn new(log: Log) -> Self {
        Self {
            log,
            add_error: Mutex::new(None),
            role_error: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn failing_add(self, error: ProvisioningError) -> Self {
        *self
            .add_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(error);
        self
    }

    #[must_use]
    pub fn failing_role(self, error: ProvisioningError) -> Self {
        *self
            .role_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(error);
        self
    }
}

#[async_trait]
impl ProvisioningWrites for RecordingWrites {
    async fn update_user_role(&self, user_id: &str, role: &str) -> Result<(), ProvisioningError> {
        record(&self.log, format!("role:{user_id}:{role}"));
        match self
            .role_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn add_team_member(
        &self,
        user_id: &str,
        team: &LiteLLMTeamTable,
        principal: &UserAPIKeyAuth,
    ) -> Result<(), ProvisioningError> {
        record(
            &self.log,
            format!(
                "add:{user_id}:{}:{}",
                team.fields.base.team_id,
                principal_role(principal),
            ),
        );
        match self
            .add_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn patch_team_membership(
        &self,
        user_id: &str,
        teams_to_add: &[String],
        teams_to_remove: &[String],
    ) {
        record(
            &self.log,
            format!("patch:{user_id}:{teams_to_add:?}:{teams_to_remove:?}"),
        );
    }
}

// The principal as the token serializer renders it; the fake reads the role the add ran as.
fn principal_role(principal: &UserAPIKeyAuth) -> String {
    #[derive(serde::Deserialize)]
    struct RecordedPrincipal {
        user_role: Option<UserRole>,
    }
    let text = serde_json::to_string(principal).expect("the principal serializes");
    let view: RecordedPrincipal = serde_json::from_str(&text).expect("the principal reads back");
    view.user_role
        .map_or_else(String::new, |role| role.to_string())
}

// The cache sync_user_role_and_teams writes, with LiteLLM's management ttl.
pub struct RecordingCache {
    log: Log,
    ttl: f64,
}

impl RecordingCache {
    #[must_use]
    pub const fn new(log: Log, ttl: f64) -> Self {
        Self { log, ttl }
    }
}

#[async_trait]
impl UserCache for RecordingCache {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }

    async fn write(
        &self,
        key: &str,
        user: &LiteLLMUserTable,
        ttl: f64,
    ) -> Result<(), UserCacheError> {
        record(
            &self.log,
            format!(
                "cache:{key}:{ttl}:{}:{}",
                user.teams.join("|"),
                user.user_role.clone().unwrap_or_default(),
            ),
        );
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        self.ttl
    }
}

// A ProxyException the write services raise, shaped the way LiteLLM's add raises it.
#[must_use]
pub fn proxy_exception(error_type: &str, status: i64) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: format!("{error_type} raised"),
        error_type: error_type.to_owned(),
        param: None,
        code: ExceptionCode::Status(status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[must_use]
pub fn proxy_error(error_type: &str, status: i64) -> ProvisioningError {
    ProvisioningError::Proxy(Box::new(proxy_exception(error_type, status)))
}
