use super::Engine;
use crate::routes::user_management::Effects;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_management::scim_member_provision::{ProvisionError, Provisioner};
use betterlite_server_management::scim_records::group::Group;
use betterlite_server_management::user_management::CreateSettings;
use chrono::Utc;

impl Engine {
    pub(super) async fn admit(
        &self,
        stores: &RoutedStores,
        group: &Group,
    ) -> Result<Vec<String>, ProvisionError> {
        let settings = &self.server.config.sections;
        let defaults = self.create.defaults.users();
        let now = Utc::now();
        let effects = Effects {
            engine: &self.users,
            stores,
            tasks: &self.server.auth_key_lookup.tasks,
        };
        let provisioner = Provisioner {
            store: stores.writer.as_ref(),
            scim: &settings.scim_role_settings.roles,
            effects: &effects,
            org_adder: &effects,
            team_adder: self.add.as_ref(),
            settings: CreateSettings {
                fields: &settings.user_fields,
                defaults: defaults.params.as_ref(),
                teams: &defaults.teams,
                reset: &settings.budget_reset,
                clocks: ResetClocks {
                    reset_now: now,
                    calendar_now: now,
                    calendar_timezone: None,
                },
                zones: &self.create.database,
            },
        };
        let result = Box::pin(provisioner.extract_group_member_ids(group)).await?;
        Ok(result.all_member_ids)
    }
}
