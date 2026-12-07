use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::effective_user_role;

use crate::plugin_routes::routes::caller_identity;
use crate::spend::visibility::roles::is_admin_view_safe;
use crate::spend::visibility::service::SpendLogVisibility;
use crate::team_access::caller::TeamCaller;

// B1704's lookup, behind a seam so the route tests never need a user row or a team row
#[async_trait]
pub trait TeamScope: Send + Sync {
    async fn visible_team_ids(&self, caller: &TeamCaller) -> Vec<String>;
}

#[async_trait]
impl TeamScope for SpendLogVisibility {
    // no test builds B1704's service, whose user lookup needs a database and SSO; a mutant of this delegation never runs
    #[cfg_attr(test, mutants::skip)]
    async fn visible_team_ids(&self, caller: &TeamCaller) -> Vec<String> {
        self.permitted_teams_or_empty(caller).await
    }
}

// admin callers get no predicate at all; everyone else gets the own-user OR permitted-team predicate
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Visibility {
    Unrestricted,
    Restricted {
        user_id: Option<String>,
        team_ids: Vec<String>,
    },
}

// user_api_key_dict: the id and role the auth dependency publishes, with an unknown role falling back
pub(super) fn team_caller(principal: &Principal) -> Result<TeamCaller, serde_json::Error> {
    let identity = caller_identity(principal)?;
    Ok(TeamCaller {
        user_id: identity.user_id,
        user_role: Some(effective_user_role(identity.user_role.as_deref())),
        team_id: None,
        team_service_account: false,
    })
}

pub(super) async fn visibility(scope: Option<&dyn TeamScope>, caller: &TeamCaller) -> Visibility {
    if is_admin_view_safe(caller) {
        return Visibility::Unrestricted;
    }
    let team_ids = match scope {
        Some(team_scope) => team_scope.visible_team_ids(caller).await,
        None => Vec::new(),
    };
    Visibility::Restricted {
        user_id: caller.user_id.clone(),
        team_ids,
    }
}
