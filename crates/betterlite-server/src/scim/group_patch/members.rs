use super::Services;
use crate::routes::user_management::Effects;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_management::scim_access_reconciliation::membership::{
    RosterWrite,
    error::RosterWriteError,
    ports::{MemberRequest, TeamMembershipWrite},
};
use betterlite_server_management::scim_member_provision::{
    GROUP_PATCH, ProvisionError, Provisioner,
};
use betterlite_server_management::scim_records::group::Member;
use betterlite_server_management::user_fields::membership::TeamAddCall;
use betterlite_server_management::user_management::CreateSettings;
use chrono::Utc;

impl Services {
    pub(super) async fn admit_members(
        &self,
        stores: &RoutedStores,
        members: &[Member],
    ) -> Result<Vec<String>, ProvisionError> {
        let server = &self.users.server;
        let effects = Effects {
            engine: &self.users,
            stores,
            tasks: &server.auth_key_lookup.tasks,
        };
        let config = &server.config.sections;
        let now = Utc::now();
        let clocks = ResetClocks {
            reset_now: now,
            calendar_now: now,
            calendar_timezone: None,
        };
        let settings = CreateSettings {
            fields: &config.user_fields,
            defaults: config
                .auth_user_lookup
                .default_internal_user_params
                .as_ref(),
            teams: &config.default_user_teams,
            reset: &config.budget_reset,
            clocks,
            zones: &self.zones,
        };
        let provisioner = Provisioner {
            store: stores.writer.as_ref(),
            settings,
            effects: &effects,
            org_adder: &effects,
            team_adder: self.users.teams.as_ref(),
            scim: &config.scim_role_settings.roles,
        };
        let resolved = Box::pin(provisioner.resolve_group_member_ids(members, GROUP_PATCH)).await?;
        Ok(resolved.all_member_ids)
    }
}

#[async_trait]
impl TeamMembershipWrite for Services {
    async fn write_member(
        &self,
        write: &RosterWrite,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        match MemberRequest::from(write) {
            MemberRequest::Remove(member) => self.delete.remove_member(&member, auth).await?,
            MemberRequest::Add(member) => {
                let call = TeamAddCall {
                    caller: auth,
                    request: &member,
                };
                self.users.teams.add_native(&call).await?;
            }
        }
        Ok(())
    }
}
