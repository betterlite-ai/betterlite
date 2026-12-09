use std::fmt;

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::access_group_sync::team::TeamSyncError;
use crate::key_patch_fields::error::KeyPatchError;
use crate::object_permissions::error::ObjectPermissionError;
use crate::resource_delegation::admin_grant::AdminGrantError;
use crate::router_weight_references::error::RouterWeightError;
use crate::team_admin_fields::error::{Forbidden, TeamAdminError};
use crate::team_fields::validation::TeamMetadataError;
use crate::team_limits::guard::BudgetUpdateError;
use crate::team_member_budgets::error::TeamMemberBudgetError;
use crate::team_org_move::error::TeamOrgMoveError;
use crate::team_org_move::model_table::ModelTableError;
use crate::team_parent_limits::error::TeamLimitError;
use crate::team_patch::budget::BudgetResetError;
use crate::team_request_contracts::TeamContractError;

// The three shapes handle_exception_on_proxy keeps: an HTTPException, a ProxyException and everything else.
#[derive(Debug)]
pub enum TeamUpdateError {
    Http { status: u16, message: String },
    Proxy(Box<ProxyException>),
    Plain { message: String },
}

impl TeamUpdateError {
    #[must_use]
    pub fn http(status: u16, message: impl AsRef<str>) -> Self {
        Self::Http {
            status,
            message: message.as_ref().to_owned(),
        }
    }

    #[must_use]
    pub fn plain(message: impl AsRef<str>) -> Self {
        Self::Plain {
            message: message.as_ref().to_owned(),
        }
    }

    #[must_use]
    pub fn status_code(&self) -> u16 {
        match self {
            Self::Http { status, .. } => *status,
            Self::Proxy(exception) => exception.code.parse::<u16>().unwrap_or(500),
            Self::Plain { .. } => 500,
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Http { message, .. } | Self::Plain { message } => message.as_str(),
            Self::Proxy(exception) => exception.message.as_str(),
        }
    }
}

impl fmt::Display for TeamUpdateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for TeamUpdateError {}

impl From<ManagementGuardError> for TeamUpdateError {
    fn from(error: ManagementGuardError) -> Self {
        match error.status_code() {
            Some(status) => Self::http(u16::from(status), error.to_string()),
            None => Self::plain(error.to_string()),
        }
    }
}

impl From<AuthLimitInputsError> for TeamUpdateError {
    fn from(error: AuthLimitInputsError) -> Self {
        Self::http(403, error.to_string())
    }
}

impl From<TeamAccessError> for TeamUpdateError {
    fn from(error: TeamAccessError) -> Self {
        match error.status() {
            Some(status) => Self::http(status, error.to_string()),
            None => Self::plain(error.to_string()),
        }
    }
}

impl From<KeyPatchError> for TeamUpdateError {
    fn from(error: KeyPatchError) -> Self {
        match error.response() {
            (Some(status), _) => Self::http(status, error.to_string()),
            (None, _) => Self::plain(error.to_string()),
        }
    }
}

impl From<TeamAdminError> for TeamUpdateError {
    fn from(error: TeamAdminError) -> Self {
        match error {
            TeamAdminError::Contract { source } => Self::from(source),
            TeamAdminError::Key { source } => Self::plain(source.to_string()),
            TeamAdminError::NotAnObject | TeamAdminError::UnhashableWindow => {
                Self::plain(error.to_string())
            }
        }
    }
}

impl From<Forbidden> for TeamUpdateError {
    fn from(error: Forbidden) -> Self {
        Self::http(403, error.to_string())
    }
}

impl From<DecodeError> for TeamUpdateError {
    fn from(error: DecodeError) -> Self {
        Self::plain(error.to_string())
    }
}

impl From<BudgetUpdateError> for TeamUpdateError {
    fn from(error: BudgetUpdateError) -> Self {
        Self::http(403, error.to_string())
    }
}

impl From<TeamContractError> for TeamUpdateError {
    fn from(error: TeamContractError) -> Self {
        Self::http(422, error.to_string())
    }
}

impl From<RouterWeightError> for TeamUpdateError {
    fn from(error: RouterWeightError) -> Self {
        match error.status_code() {
            Some(status) => Self::http(u16::from(status), error.to_string()),
            None => Self::plain(error.to_string()),
        }
    }
}

impl From<TeamMetadataError> for TeamUpdateError {
    fn from(error: TeamMetadataError) -> Self {
        Self::http(error.status(), error.message().to_owned())
    }
}

impl From<TeamOrgMoveError> for TeamUpdateError {
    fn from(error: TeamOrgMoveError) -> Self {
        if let Some(exception) = error.proxy_exception() {
            return Self::Proxy(Box::new(exception.clone()));
        }
        match error.status_code() {
            Some(status) => Self::http(u16::from(status), error.to_string()),
            None => Self::plain(error.to_string()),
        }
    }
}

impl From<TeamLimitError> for TeamUpdateError {
    fn from(error: TeamLimitError) -> Self {
        match error {
            TeamLimitError::Rejected(rejection) => Self::http(400, rejection.to_string()),
            TeamLimitError::ModelLimits { .. }
            | TeamLimitError::Caller(_)
            | TeamLimitError::MissingOrganization
            | TeamLimitError::Database(_)
            | TeamLimitError::TeamQuery(_)
            | TeamLimitError::UserLookup(_) => Self::plain(error.to_string()),
        }
    }
}

impl From<AdminGrantError> for TeamUpdateError {
    fn from(error: AdminGrantError) -> Self {
        match error {
            AdminGrantError::Denied(denial) => Self::http(403, denial.detail),
            AdminGrantError::Existing(_) => Self::plain(error.to_string()),
        }
    }
}

impl From<ObjectPermissionError> for TeamUpdateError {
    fn from(error: ObjectPermissionError) -> Self {
        match error.status_code() {
            Some(status) => Self::http(u16::from(status), error.to_string()),
            None => Self::plain(error.to_string()),
        }
    }
}

impl From<ModelTableError> for TeamUpdateError {
    fn from(error: ModelTableError) -> Self {
        Self::plain(error.to_string())
    }
}

impl From<TeamSyncError> for TeamUpdateError {
    fn from(error: TeamSyncError) -> Self {
        Self::plain(error.to_string())
    }
}

impl From<InvalidationError> for TeamUpdateError {
    fn from(error: InvalidationError) -> Self {
        Self::plain(error.to_string())
    }
}

impl From<TeamQueryError> for TeamUpdateError {
    fn from(error: TeamQueryError) -> Self {
        Self::plain(error.to_string())
    }
}

impl From<BudgetResetError> for TeamUpdateError {
    fn from(error: BudgetResetError) -> Self {
        Self::plain(error.to_string())
    }
}

impl From<TeamMemberBudgetError> for TeamUpdateError {
    fn from(error: TeamMemberBudgetError) -> Self {
        match error {
            TeamMemberBudgetError::Problem(problem) => {
                Self::http(problem.0.status, problem.to_string())
            }
            TeamMemberBudgetError::Budget(rejected) => Self::http(400, rejected.to_string()),
            TeamMemberBudgetError::Access(access) => Self::from(access),
            TeamMemberBudgetError::Team(query) => Self::from(query),
            TeamMemberBudgetError::Database(_)
            | TeamMemberBudgetError::Invalidation(_)
            | TeamMemberBudgetError::Caller(_)
            | TeamMemberBudgetError::MetadataNotObject
            | TeamMemberBudgetError::Audit(_) => Self::plain(error.to_string()),
        }
    }
}
