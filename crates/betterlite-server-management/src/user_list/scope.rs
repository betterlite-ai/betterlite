use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;

use super::error::UserListError;
use super::filter::comma_values;

#[async_trait]
pub trait UserSource: Send + Sync {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserLookupError>;
}

#[async_trait]
impl UserSource for UserLookup {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        self.get_user_object(UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: None,
        })
        .await
    }
}

pub async fn organization_scope(
    caller: &Principal,
    requested: Option<&str>,
    users: Option<&dyn UserSource>,
) -> Result<Option<String>, UserListError> {
    if caller_has_admin_view(caller) {
        return Ok(requested.map(str::to_owned));
    }
    let identity = caller.user.as_ref().ok_or(UserListError::Forbidden)?;
    let source = users.ok_or(UserLookupError::NoDatabase)?;
    let stored = match source.user(&identity.id).await {
        Ok(row) => row.ok_or(UserListError::Forbidden)?,
        Err(UserLookupError::NotFound(_) | UserLookupError::UserMissing(_)) => {
            return Err(UserListError::Forbidden);
        }
        Err(error) => return Err(UserListError::Lookup(error)),
    };
    let allowed: Vec<String> = stored
        .organization_memberships
        .unwrap_or_default()
        .into_iter()
        .filter(|membership| membership.user_role.as_deref() == Some("org_admin"))
        .map(|membership| membership.organization_id)
        .collect();
    if allowed.is_empty() {
        return Err(UserListError::Forbidden);
    }
    if let Some(raw) = requested.filter(|text| !text.is_empty()) {
        let requested_ids: BTreeSet<String> = comma_values(raw).into_iter().collect();
        let intersection: BTreeSet<String> = allowed
            .into_iter()
            .filter(|id| requested_ids.contains(id))
            .collect();
        if intersection.is_empty() {
            return Err(UserListError::Organization);
        }
        return Ok(Some(intersection.into_iter().collect::<Vec<_>>().join(",")));
    }
    Ok(Some(allowed.join(",")))
}
