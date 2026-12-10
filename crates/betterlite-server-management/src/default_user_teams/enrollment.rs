use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::{DefaultTeamEnrollment, PortError};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::default_user_teams::{DefaultTeam, Settings};
use futures_util::future::join_all;

use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::user_fields::membership::{TeamAddCall, TeamMemberAdder};

use super::requests::team_request;

// check_if_default_team_set: the config projection already typed the teams; a mixed value was logged and dropped there
#[must_use]
pub fn check_if_default_team_set(settings: &Settings) -> Option<&[DefaultTeam]> {
    settings.teams.check()
}

// add_new_user_to_default_team: build every request first, then wait for all of them and discard the results
pub async fn add_new_user_to_default_team(
    adder: &dyn TeamMemberAdder,
    user_id: &str,
    user_email: Option<&str>,
    auth: &UserAPIKeyAuth,
    teams: &[DefaultTeam],
) {
    let requests: Vec<TeamMemberAddRequest> = teams
        .iter()
        .map(|team| team_request(user_id, user_email, team))
        .collect();
    // the calls outlive the gather, since each add borrows its call for the whole future
    let calls: Vec<TeamAddCall<'_>> = requests
        .iter()
        .map(|request| TeamAddCall {
            request,
            caller: auth,
        })
        .collect();
    let adds = calls.iter().map(|call| adder.add_member(call));
    join_all(adds).await;
}

// B736's port, run with the identity and proxy_admin auth the source passes from get_user_object
pub struct ConfiguredDefaultTeams {
    settings: Settings,
    adder: Arc<dyn TeamMemberAdder>,
}

impl ConfiguredDefaultTeams {
    #[must_use]
    pub fn new(settings: Settings, adder: Arc<dyn TeamMemberAdder>) -> Self {
        Self { settings, adder }
    }
}

#[async_trait]
impl DefaultTeamEnrollment for ConfiguredDefaultTeams {
    async fn enroll(
        &self,
        user_id: &str,
        user_email: Option<&str>,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), PortError> {
        let Some(teams) = check_if_default_team_set(&self.settings) else {
            return Ok(());
        };
        // the source's `if default_teams:` is false for an empty list, string or mapping
        if teams.is_empty() {
            return Ok(());
        }
        add_new_user_to_default_team(self.adder.as_ref(), user_id, user_email, auth, teams).await;
        Ok(())
    }
}
