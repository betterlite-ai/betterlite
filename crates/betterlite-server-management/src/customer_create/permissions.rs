use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::server_record::MCPServer;

use crate::object_permissions::error::ObjectPermissionError;
// ast-grep-ignore: no-long-names
use crate::object_permissions::update::handle_update_object_permission_common;

// B816's update entry, injected so B831 can hand the helper a client without this module owning one.
#[async_trait]
pub trait ObjectPermissionUpdates: Send + Sync {
    async fn update_object_permission(
        &self,
        data: &mut BTreeMap<String, JsonData>,
        existing_object_permission_id: Option<&str>,
    ) -> Result<Option<String>, ObjectPermissionError>;
}

pub struct DbObjectPermissionUpdates<'db> {
    pub client: Option<PrismaClient<'db>>,
    pub registry: &'db [&'db MCPServer],
}

#[async_trait]
impl ObjectPermissionUpdates for DbObjectPermissionUpdates<'_> {
    async fn update_object_permission(
        &self,
        data: &mut BTreeMap<String, JsonData>,
        existing_object_permission_id: Option<&str>,
    ) -> Result<Option<String>, ObjectPermissionError> {
        // ast-grep-ignore: no-long-names
        handle_update_object_permission_common(
            data,
            existing_object_permission_id,
            self.client,
            self.registry,
        )
        .await
    }
}

// _handle_customer_object_permission_update: only a present key acts, and a null result never clears an id.
pub async fn handle_customer_object_permission_update(
    non_default_values: &mut BTreeMap<String, JsonData>,
    existing_object_permission_id: Option<&str>,
    update_end_user_table_data: &mut BTreeMap<String, JsonData>,
    permissions: &dyn ObjectPermissionUpdates,
) -> Result<(), ObjectPermissionError> {
    if !non_default_values.contains_key("object_permission") {
        return Ok(());
    }
    let updated = permissions
        .update_object_permission(non_default_values, existing_object_permission_id)
        .await?;
    if let Some(object_permission_id) = updated {
        update_end_user_table_data.insert(
            "object_permission_id".to_owned(),
            JsonData::String(object_permission_id),
        );
    }
    Ok(())
}
