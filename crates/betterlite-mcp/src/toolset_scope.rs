use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::toolset_scope::{pin_toolset, scope_to_toolset, toolset_view};
use thiserror::Error;

use crate::rest_access::error::{RestAccessError, RestDetail};

mod tests;

const NO_MCP_DETAIL: &str = "API key is scoped to no MCP servers; toolset access is denied.";

#[derive(Debug, Eq, Error, PartialEq)]
pub enum ToolsetScopeError {
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    Port(String),
}

impl From<ToolsetScopeError> for RestAccessError {
    fn from(error: ToolsetScopeError) -> Self {
        match error {
            ToolsetScopeError::Forbidden(detail) => Self::Http {
                status: 403,
                detail: RestDetail::Text(detail),
            },
            ToolsetScopeError::Port(detail) => Self::Port(detail),
        }
    }
}

pub trait ActingUsers: Send + Sync {
    fn acting_user_auth(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, ToolsetScopeError>> + Send;
}

pub trait GrantedToolsets: Send + Sync {
    fn granted_toolset_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = BTreeSet<String>> + Send;
}

pub trait ToolsetPermissions: Send + Sync {
    fn toolset_permissions(
        &self,
        toolset_ids: &[String],
        requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<BTreeMap<String, Vec<String>>, ToolsetScopeError>> + Send;
}

pub struct ToolsetScope<Acting, Granted, Permissions> {
    pub acting: Acting,
    pub granted: Granted,
    pub permissions: Permissions,
}

fn forbidden(toolset_id: &str) -> ToolsetScopeError {
    ToolsetScopeError::Forbidden(format!(
        "API key does not have access to toolset '{toolset_id}'."
    ))
}

impl<Acting, Granted, Permissions> ToolsetScope<Acting, Granted, Permissions>
where
    Acting: ActingUsers,
    Granted: GrantedToolsets,
    Permissions: ToolsetPermissions,
{
    pub async fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        toolset_id: &str,
    ) -> Result<UserAPIKeyAuth, ToolsetScopeError> {
        if toolset_view(auth).opts_out_of_mcp.0 {
            return Err(ToolsetScopeError::Forbidden(NO_MCP_DETAIL.to_owned()));
        }
        let acting = self.acting.acting_user_auth(auth).await?;
        let view = toolset_view(&acting);
        let permitted = view.has_admin_view.0
            || self
                .granted
                .granted_toolset_ids(&acting)
                .await
                .contains(toolset_id);
        if !permitted {
            return Err(forbidden(toolset_id));
        }
        if view.admitted_subject.0 {
            let listed = match view.session_resource_server_id {
                Some(resource_server_id) => self
                    .permissions
                    .toolset_permissions(&[toolset_id.to_owned()], view.requires_fresh_policy.0)
                    .await?
                    .contains_key(resource_server_id),
                None => true,
            };
            if !listed {
                return Err(forbidden(toolset_id));
            }
            return Ok(pin_toolset(&acting, toolset_id));
        }
        let permissions = self
            .permissions
            .toolset_permissions(&[toolset_id.to_owned()], false)
            .await?;
        Ok(scope_to_toolset(&acting, toolset_id, &permissions))
    }

    pub async fn toolset_server_ids(
        &self,
        toolset_id: &str,
    ) -> Result<BTreeSet<String>, ToolsetScopeError> {
        let permissions = self
            .permissions
            .toolset_permissions(&[toolset_id.to_owned()], false)
            .await?;
        Ok(permissions.into_keys().collect())
    }
}
