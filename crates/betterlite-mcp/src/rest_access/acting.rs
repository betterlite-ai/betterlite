use super::error::{RestAccessError, RestDetail};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use std::future::Future;
mod tests;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolsetRef {
    pub toolset_id: String,
}

pub trait ActingPorts: Send + Sync {
    fn acting_user_auth(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, RestAccessError>> + Send;
    // The adapter returns Http 500 with Error detail when its database is absent.
    fn toolset_by_name(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<ToolsetRef>, RestAccessError>> + Send;
    fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        toolset_id: &str,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, RestAccessError>> + Send;
}

pub async fn resolve_acting_auth<P>(
    name: Option<&str>,
    auth: &UserAPIKeyAuth,
    port: &P,
) -> Result<UserAPIKeyAuth, RestAccessError>
where
    P: ActingPorts,
{
    let Some(toolset_name) = name.filter(|text| !text.is_empty()) else {
        return port.acting_user_auth(auth).await;
    };
    let toolset =
        port.toolset_by_name(toolset_name)
            .await?
            .ok_or_else(|| RestAccessError::Http {
                status: 404,
                detail: RestDetail::Text(format!("Toolset '{toolset_name}' not found")),
            })?;
    port.apply_toolset_scope(auth, &toolset.toolset_id).await
}
