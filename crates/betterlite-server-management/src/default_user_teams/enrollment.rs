use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::{DefaultTeamEnrollment, PortError};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::default_user_teams::{DefaultTeam, Settings};
use futures_util::future::join_all;

use crate::user_fields::membership::{TeamAddCall, TeamMemberAdder};

use super::requests::team_request;

// add_new_user_to_default_team: build every request, then wait for all of them and discard the results
pub async fn add_new_user_to_default_team(
    adder: &dyn TeamMemberAdder,
    user_id: &str,
    user_email: Option<&str>,
    auth: &UserAPIKeyAuth,
    teams: &[DefaultTeam],
) {
    let adds = teams.iter().map(|team| {
        let request = team_request(user_id, user_email, team);
        async move {
            let call = TeamAddCall {
                request: &request,
                caller: auth,
            };
            adder.add_member(&call).await
        }
    });
    join_all(adds).await;
}

// B736's port, run with the identity and proxy_admin auth the source passes from get_user_object
pub struct ConfiguredDefaultTeams {
    pub settings: Settings,
    pub adder: Arc<dyn TeamMemberAdder>,
}

#[async_trait]
impl DefaultTeamEnrollment for ConfiguredDefaultTeams {
    async fn enroll(
        &self,
        user_id: &str,
        user_email: Option<&str>,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), PortError> {
        // check_if_default_team_set: the config projection already typed the teams; a mixed value was logged and dropped there
        let Some(teams) = self.settings.teams.check() else {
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
