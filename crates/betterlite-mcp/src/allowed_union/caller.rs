use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_cache::copy::copy_for_cache;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use secrecy::SecretString;
use serde::Deserialize;

#[derive(Default, Deserialize)]
pub(super) struct Caller {
    pub(super) object_permission: Option<Permission>,
    pub(super) user_id: Option<String>,
    pub(super) user_role: Option<UserRole>,
    pub(super) api_key: Option<SecretString>,
}
#[derive(Deserialize)]
pub(super) struct Permission {
    pub(super) mcp_servers: Option<Vec<String>>,
}
impl Caller {
    pub(super) fn read(auth: Option<&UserAPIKeyAuth>) -> Option<Self> {
        let Some(key) = auth else {
            return Some(Self::default());
        };
        // Clear opaque tracing state before reading the serialized, public permission fields.
        match serde_json::to_vec(&copy_for_cache(key))
            .and_then(|bytes| serde_json::from_slice(&bytes))
        {
            Ok(caller) => Some(caller),
            Err(error) => {
                tracing::warn!(%error, "Failed to read MCP caller permissions; denying access");
                None
            }
        }
    }
    pub(super) fn explicit_servers(&self, auth: Option<&UserAPIKeyAuth>) -> Option<&[String]> {
        if auth.is_some_and(|key| key_identity(key).mcp_admitted_user_subject) {
            return None;
        }
        self.object_permission.as_ref()?.mcp_servers.as_deref()
    }
}
