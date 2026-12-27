mod keys;
mod roster;
mod scope;
mod users;

use std::collections::BTreeSet;

use betterlite_auth::admitted_user::{AdmittedUserReload, DelegatedHuman as _};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::HumanSources;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::build_effective_auth_contexts;
use betterlite_config::types::Config;
use secrecy::SecretString;

use self::keys::KeyReload;
use self::roster::Roster;
use self::scope::AgentOnly;
use super::SharedAccessGroups;
use super::callers::ServerCallerReads;
use crate::state::shared::Shared;

type UserReload = AdmittedUserReload<ServerCallerReads, AgentOnly>;

pub struct ServerHumanSources {
    keys: KeyReload,
    human: UserReload,
    roster: Roster,
}

impl ServerHumanSources {
    pub(super) fn new(
        config: &Config,
        shared: &Shared,
        callers: &ServerCallerReads,
        groups: &SharedAccessGroups,
    ) -> Self {
        let human = AdmittedUserReload {
            users: callers.clone(),
            team_limits: AgentOnly,
        };
        Self {
            keys: KeyReload::new(config, shared, callers.permissions.clone()),
            human,
            roster: Roster::new(config, shared, groups),
        }
    }

    fn user_lookup(&self) -> Result<&UserLookup, AgentAccessError> {
        self.human
            .users
            .users
            .as_deref()
            .ok_or(AgentAccessError::PolicyUnavailable)
    }
}

impl HumanSources for ServerHumanSources {
    async fn reload_admitted_key(
        &self,
        key_hash: &SecretString,
        check_db_only: bool,
    ) -> Result<UserAPIKeyAuth, AgentAccessError> {
        let users = self.user_lookup()?;
        self.keys.reload(users, key_hash, check_db_only).await
    }

    async fn reload_admitted_user(
        &self,
        user_id: &str,
        requires_fresh_policy: bool,
    ) -> Result<UserAPIKeyAuth, AgentAccessError> {
        self.human
            .reload_admitted_user(user_id, requires_fresh_policy)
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
        let users = self.user_lookup()?;
        Ok(Box::pin(
            self.roster
                .sources(&self.human, users, human, allowed_team_ids),
        )
        .await)
    }

    async fn effective_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<UserAPIKeyAuth>, AgentAccessError> {
        let users = self.user_lookup()?;
        Ok(build_effective_auth_contexts(auth, users, &self.human).await)
    }
}
