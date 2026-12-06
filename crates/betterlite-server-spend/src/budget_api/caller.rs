use betterlite_auth::auth_identity::records::Principal;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;

pub const PROXY_ADMIN_ROLE: &str = "proxy_admin";

// The facts of user_api_key_dict the six routes read: the actor columns, the role gate and the admin view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub user_id: Option<String>,
    pub user_role: Option<String>,
    pub admin_view: bool,
}

impl Caller {
    pub fn from_principal(principal: &Principal) -> Result<Self, serde_json::Error> {
        let identity = caller_identity(principal)?;
        Ok(Self {
            user_id: identity.user_id,
            user_role: identity.user_role,
            admin_view: caller_has_admin_view(principal),
        })
    }

    #[must_use]
    pub fn actor(&self) -> &str {
        self.user_id
            .as_deref()
            // LiteLLM writes the proxy admin name when the authenticated key names no user
            .unwrap_or(LITELLM_PROXY_ADMIN_NAME)
    }

    #[must_use]
    pub fn is_proxy_admin(&self) -> bool {
        self.user_role
            .as_deref()
            // LiteLLM compares the role text, so the viewer role does not pass
            .is_some_and(|role| role == PROXY_ADMIN_ROLE)
    }

    #[must_use]
    pub fn describe_role(&self) -> &str {
        self.user_role
            .as_deref()
            // the rejection text appends the key's own role, or Python's None
            .unwrap_or("None")
    }
}
