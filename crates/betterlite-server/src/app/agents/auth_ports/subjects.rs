use std::collections::BTreeSet;
use std::future::ready;
use std::sync::Arc;

use betterlite_auth::admitted_user::AdmittedUserReload;
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::HumanSources;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::auth_tenant_budgets::organization::max_budget_check;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::build_effective_auth_contexts;
use betterlite_auth::source_auth::{scoped_source_auth, source_identity};
use betterlite_auth::team_budget_admission::TeamRequest as BudgetRequest;
use betterlite_auth::team_budget_admission::hard::team_max_budget_check;
use betterlite_auth::team_budget_admission::sources::Membership;
use betterlite_auth::ui_session_identity::UiSessionTeams as _;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_server_mcp::mcp::live_admission::INVALID_CREDENTIAL_DETAIL;
use indexmap::IndexSet;
use secrecy::SecretString;
use tracing::warn;

use self::reads::{AgentOnly, SubjectReads};
use crate::state::central_auth_checks::collaborators::CheckCollaborators;

pub(crate) mod reads;
pub(crate) struct DelegatedSubjects {
    pub(crate) reload: AdmittedUserReload<SubjectReads, AgentOnly>,
    pub(crate) checks: Arc<CheckCollaborators>,
    pub(crate) organizations: Arc<OrgLookup>,
    pub(crate) max_recurse_depth: i64,
}

impl HumanSources for DelegatedSubjects {
    // The verified human on a delegated JWT is the only subject this resolver may use.
    fn reload_admitted_key(
        &self,
        _key_hash: &SecretString,
        _check_db_only: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::Rejected {
            status: 401,
            detail: INVALID_CREDENTIAL_DETAIL.to_owned(),
        }))
    }

    async fn reload_admitted_user(
        &self,
        user_id: &str,
        requires_fresh_policy: bool,
    ) -> Result<UserAPIKeyAuth, AgentAccessError> {
        self.reload
            .reload(user_id, requires_fresh_policy)
            .await
            .map_err(|error| AgentAccessError::Rejected {
                status: error.status(),
                detail: error.to_string(),
            })
    }

    async fn admitted_subject_sources(
        &self,
        human: &UserAPIKeyAuth,
        allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> Result<Vec<UserAPIKeyAuth>, AgentAccessError> {
        let identity = source_identity(human);
        let mut sources = vec![scoped_source_auth(human, None, identity.org_id, true)];
        let Some(user_id) = identity.user_id else {
            return Ok(sources);
        };
        let teams = self
            .reload
            .users
            .lookup
            .user_teams(user_id, identity.requires_fresh_policy)
            .await;
        let found = match teams {
            Ok(rows) => rows.unwrap_or_default(),
            Err(error) => {
                warn!(%error, "Cannot load delegated team memberships");
                return Ok(sources);
            }
        };
        let distinct: IndexSet<_> = found
            .into_iter()
            .filter(|id| !id.is_empty() && id != UI_TEAM_ID)
            .filter(|id| allowed_team_ids.is_none_or(|allowed| allowed.contains(id)))
            .collect();
        for team_id in distinct {
            if let Some(source) = self.team_source(human, user_id, &team_id).await {
                sources.push(source);
            }
        }
        Ok(sources)
    }

    async fn effective_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<UserAPIKeyAuth>, AgentAccessError> {
        let teams = self.reload.users.lookup.as_ref();
        Ok(build_effective_auth_contexts(auth, teams, &self.reload).await)
    }
}

impl DelegatedSubjects {
    async fn team_source(
        &self,
        human: &UserAPIKeyAuth,
        user_id: &str,
        team_id: &str,
    ) -> Option<UserAPIKeyAuth> {
        let identity = source_identity(human);
        let request = TeamRequest {
            team_id,
            source: if identity.requires_fresh_policy {
                TeamSource::Writer
            } else {
                TeamSource::CacheThenDatabase
            },
            team_id_upsert: false,
        };
        let team = match get_team_object(&self.reload.users.teams, request).await {
            Ok(row) => row.team,
            Err(error) => {
                warn!(team_id, %error, "Skipping unreadable delegated team");
                return None;
            }
        };
        let base = &team.fields.base;
        if !base
            .members_with_roles
            .iter()
            .any(|member| member.base.user_id.as_deref() == Some(user_id))
        {
            return None;
        }
        let org_id = base.organization_id.as_deref().or(identity.org_id);
        let mut source = scoped_source_auth(human, Some(team_id), org_id, false);
        self.within_budget(&team, &mut source)
            .await
            .then_some(source)
    }

    async fn within_budget(&self, team: &LiteLLMTeamTable, source: &mut UserAPIKeyAuth) -> bool {
        let models = ModelAccessContext {
            view: Some(self.checks.view.as_ref()),
            global_model_aliases: &self.checks.global_model_aliases,
            compaction: None,
            provider: self.checks.provider.as_ref(),
            max_recurse_depth: self.max_recurse_depth,
        };
        let admission = self.checks.teams.admission(&models);
        let request = BudgetRequest {
            team: Some(team),
            token: Some(source),
            user_email: None,
            model: &RequestedModels::None,
            membership: Membership::Unloaded,
        };
        if let Err(error) = team_max_budget_check(&admission, &request).await {
            warn!(%error, "Skipping delegated team after team budget rejection");
            return false;
        }
        let tenant = TenantAdmission {
            reader: self.checks.spend.as_ref(),
            alerts: Some(self.checks.tenant_alerts.as_ref()),
        };
        if let Err(error) =
            max_budget_check(Some(source), Some(team), Some(&self.organizations), &tenant).await
        {
            warn!(%error, "Skipping delegated team after organization budget rejection");
            return false;
        }
        true
    }
}
