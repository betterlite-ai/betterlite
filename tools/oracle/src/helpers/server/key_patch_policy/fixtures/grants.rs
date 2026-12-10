use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_patch_policy::deps::PermissionGrants;
use betterlite_server_management::key_regenerate::error::http_error;
use betterlite_server_management::resource_delegation::ObjectPermissionGrants;

use super::script::Script;

#[async_trait]
impl PermissionGrants for Script {
    async fn mcp_servers(
        &self,
        permission: &mut JsonData,
        team: Option<&TeamFields>,
        _is_proxy_admin: bool,
        existing_key_permission: Option<&ObjectPermissionGrants>,
    ) -> Result<(), CaughtFailure> {
        let team_id = team.map_or("", |fields| fields.base.team_id.as_str());
        let existing = existing_key_permission.map_or(0, |grants| grants.mcp_servers.len());
        self.note(format!("mcp_servers:{team_id}:{existing}"));
        self.deny("mcp_servers", 403)?;
        if let Some(servers) = &self.normalize_mcp {
            let JsonData::Object(fields) = permission else {
                return Err(http_error(
                    500,
                    String::from("the permission is not an object"),
                ));
            };
            let listed = servers.iter().cloned().map(JsonData::String).collect();
            fields.insert(String::from("mcp_servers"), JsonData::Array(listed));
        }
        Ok(())
    }

    async fn search_tools(
        &self,
        _permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        let team_id = team.map_or("", |fields| fields.base.team_id.as_str());
        self.note(format!(
            "search_tools:{team_id}:{}",
            u8::from(is_proxy_admin)
        ));
        self.deny("search_tools", 403)
    }

    async fn vector_stores(
        &self,
        _permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        if let Some(fields) = team {
            self.note(format!(
                "vector_stores:{}:{}",
                fields.base.team_id,
                u8::from(is_proxy_admin)
            ));
        } else {
            self.note(format!("vector_stores::{}", u8::from(is_proxy_admin)));
        }
        self.deny("vector_stores", 403)
    }
}
