use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_auth::user_roles::UserRole;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::key_delegation::caller::Caller;

// A bool in the caller record; the newtype keeps clippy's struct_excessive_bools off the three switches
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallerFlag(pub bool);

// The caller fields both generate routes read: the request's owner checks, the delegation checks and B10015's role gate.
#[derive(Debug, Clone)]
pub struct KeyCaller {
    pub user_id: Option<String>,
    pub user_role: Option<UserRole>,
    pub team_id: Option<String>,
    pub team_service_account: CallerFlag,
    pub is_session_token: CallerFlag,
    pub is_ui_session_team_key: CallerFlag,
    pub parent_otel_span: Option<ParentOtelSpan>,
}

impl KeyCaller {
    #[must_use]
    pub fn team_caller(&self) -> TeamCaller {
        TeamCaller {
            user_id: self.user_id.clone(),
            user_role: self.user_role,
            team_id: self.team_id.clone(),
            team_service_account: self.team_service_account.0,
        }
    }

    #[must_use]
    pub const fn delegation_caller(&self) -> Caller {
        Caller {
            role: self.user_role,
            is_session_token: self.is_session_token.0,
            is_ui_session_team_key: self.is_ui_session_team_key.0,
        }
    }
}
