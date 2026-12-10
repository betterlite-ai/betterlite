use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::spend_writes::invalidation::invalidate_spend_counter;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::{KeyUserWrites, UserUpdate};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::audit_events::callbacks::AuditCallbackFuture;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::sink::ObjectAuditLog;
use betterlite_server_base::key_fields::decode::to_json;

use super::PostgresUserUpdates;
use crate::key_patch_fields::Row;
use crate::key_patch_fields::metadata::{MetadataContext, prepare_metadata_fields};
use crate::object_permissions::update::handle_update_object_permission_common as update_object_permission; // ast-grep-ignore: no-long-names
use crate::ui_sessions::revoke::{Revocation, revoke_ui_session_keys};
use crate::user_fields::password::{PasswordDeps, hash_password_in_dict};
use crate::user_update::effects::{UserSelector, UserUpdateAudit, UserUpdateEffects};
use crate::user_update::error::UserUpdateError;

// Prisma row: unloaded relations as null; the password only for the bare-model insert.
#[derive(serde::Serialize)]
struct PrismaUserRow<'row> {
    #[serde(flatten)]
    user: &'row LiteLLMUserTable,
    invitations_created: Option<JsonData>,
    invitations_updated: Option<JsonData>,
    invitations_user: Option<JsonData>,
    litellm_organization_table: Option<JsonData>,
    verified_subjects: Option<JsonData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<JsonData>,
}
fn prisma_row(row: &LiteLLMUserTable, with_password: bool) -> Result<JsonData, UserUpdateError> {
    let projection = PrismaUserRow {
        user: row,
        invitations_created: None,
        invitations_updated: None,
        invitations_user: None,
        litellm_organization_table: None,
        verified_subjects: None,
        password: with_password.then_some(JsonData::Null),
    };
    to_json(&projection).map_err(UserUpdateError::from)
}

#[async_trait]
impl UserUpdateEffects for PostgresUserUpdates {
    fn database_connected(&self) -> bool {
        self.store.is_some()
    }

    fn new_user_id(&self) -> String {
        (self.new_user_id)()
    }

    async fn find_first(
        &self,
        selector: UserSelector<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserUpdateError> {
        let rows = self.users(selector).await?;
        Ok(rows.into_iter().next())
    }

    async fn email_matches(&self, email: &str) -> Result<Vec<LiteLLMUserTable>, UserUpdateError> {
        self.users(UserSelector::Email(email)).await
    }

    async fn hash_password(
        &self,
        values: &mut Row,
        prevalidated: bool,
    ) -> Result<(), UserUpdateError> {
        let deps = PasswordDeps {
            policy: &self.policy,
            hashing: self.hashing.as_ref(),
            breach: self.breach.as_ref(),
        };
        hash_password_in_dict(&deps, values, prevalidated)
            .await
            .map_err(UserUpdateError::from)
    }

    async fn prepare_metadata(
        &self,
        request: &Row,
        values: &mut Row,
        existing_metadata: &Row,
    ) -> Result<(), UserUpdateError> {
        let mut warnings = Vec::new();
        prepare_metadata_fields(
            request,
            values,
            existing_metadata,
            &mut MetadataContext {
                flags: self.flags,
                cipher: &self.cipher,
                warnings: &mut warnings,
            },
        )
        .map_err(UserUpdateError::from)?;
        for warning in warnings {
            tracing::warn!("the {warning} metadata category could not be projected");
        }
        Ok(())
    }

    async fn upsert_object_permission(
        &self,
        values: &mut Row,
        existing_id: Option<&str>,
    ) -> Result<Option<String>, UserUpdateError> {
        let store = self.database()?;
        let registry: [&MCPServer; 0] = [];
        let client = PrismaClient {
            writer: store.as_ref(),
            reader: store.as_ref(),
            availability: &self.availability,
        };
        update_object_permission(values, existing_id, Some(client), &registry)
            .await
            .map_err(UserUpdateError::from)
    }

    async fn update_user(
        &self,
        user_id: &str,
        values: &Row,
    ) -> Result<Option<JsonData>, UserUpdateError> {
        let fields = (self.write_fields)(values).map_err(UserUpdateError::from)?;
        let session = self.session().await?;
        let writes = KeyUserWrites {
            client: &session,
            ports: Self::ports(),
        };
        let request = UserUpdate {
            user_id: Some(user_id.to_owned()),
            fields,
            update_fields: None,
            custom_update_fields: None,
        };
        let updated = writes
            .update_user(&request)
            .await
            .map_err(|error| UserUpdateError::UserWrite(Arc::new(error)))?;
        let data = prisma_row(&updated.data, false)?;
        let mut response = Row::new();
        response.insert("user_id".to_owned(), JsonData::String(updated.user_id));
        response.insert("data".to_owned(), data);
        Ok(Some(JsonData::Object(response)))
    }

    async fn insert_user(&self, values: &Row) -> Result<Option<JsonData>, UserUpdateError> {
        let fields = (self.write_fields)(values).map_err(UserUpdateError::from)?;
        let session = self.session().await?;
        let writes = KeyUserWrites {
            client: &session,
            ports: Self::ports(),
        };
        let inserted = writes
            .insert_user(&fields)
            .await
            .map_err(|error| UserUpdateError::UserWrite(Arc::new(error)))?;
        Ok(Some(prisma_row(&inserted, true)?))
    }

    async fn reread_user(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserUpdateError> {
        let rows = self.users(UserSelector::UserId(user_id)).await?;
        Ok(rows.into_iter().next())
    }

    async fn revoke_ui_sessions(&self, user_id: &str) -> Result<usize, UserUpdateError> {
        let Some(sessions) = self.sessions.as_deref() else {
            return Ok(0);
        };
        let revocation = Revocation {
            sessions: Some(sessions),
            archive: Some(sessions),
            eviction: None,
        };
        Ok(revoke_ui_session_keys(
            &revocation,
            &self.caller_auth,
            user_id,
            None,
            self.changed_by.as_deref(),
        )
        .await)
    }

    fn schedule_audit(&self, audit: UserUpdateAudit) -> Result<(), UserUpdateError> {
        let Some(shared) = self.audit.as_ref() else {
            return Ok(());
        };
        let sink = Arc::clone(shared);
        let caller = self.caller.clone();
        let admin_name = self.proxy_admin_name.clone();
        let task: AuditCallbackFuture = Box::pin(async move {
            sink.create_object_audit_log(ObjectAuditLog {
                object_id: &audit.user_id,
                action: AuditAction::Updated,
                litellm_changed_by: audit.changed_by.as_deref(),
                caller: &caller,
                litellm_proxy_admin_name: admin_name.as_deref(),
                table_name: AuditTable::User,
                before_value: audit.before_value.as_deref(),
                after_value: Some(&audit.after_value),
            })
            .await;
        });
        self.audit_spawner.spawn(task);
        Ok(())
    }

    async fn invalidate_spend(&self, user_id: &str) -> Result<(), UserUpdateError> {
        if let Some(layers) = self.spend_layers.as_deref() {
            let counter_key = format!("spend:user:{user_id}");
            invalidate_spend_counter(layers, self.spend_batch.as_ref(), &counter_key).await;
        }
        Ok(())
    }

    async fn evict_user(&self, user_id: &str) -> Result<(), UserUpdateError> {
        if let Some(invalidation) = self.invalidation.as_ref() {
            invalidation
                .transport
                .evict_and_broadcast(&[user_id.to_owned()], invalidation.as_ref())
                .await;
        }
        Ok(())
    }

    async fn delete_cache_key(&self, key: &str) -> Result<(), UserUpdateError> {
        let Some(invalidation) = self.invalidation.as_ref() else {
            return Ok(());
        };
        invalidation
            .auth
            .delete_async(key)
            .await
            .map_err(|error| UserUpdateError::Cache(Arc::new(error)))
    }
}
