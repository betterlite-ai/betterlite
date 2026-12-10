use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use super::{Scripted, Step, by_email, matched};
use crate::key_patch_fields::Row;
use crate::user_update::effects::{UserSelector, UserUpdateAudit, UserUpdateEffects};
use crate::user_update::error::UserUpdateError;

#[async_trait]
impl UserUpdateEffects for Scripted {
    fn database_connected(&self) -> bool {
        self.connected
    }

    async fn find_first(
        &self,
        selector: UserSelector<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserUpdateError> {
        let (user_id, email) = match selector {
            UserSelector::UserId(user_id) => (Some(user_id.to_owned()), None),
            UserSelector::Email(email) => (None, Some(email.to_owned())),
        };
        self.record(Step::FindFirst { user_id, email });
        Ok(matched(selector, &self.rows).cloned())
    }

    async fn email_matches(&self, email: &str) -> Result<Vec<LiteLLMUserTable>, UserUpdateError> {
        self.record(Step::EmailMatches {
            email: email.to_owned(),
        });
        Ok(self
            .second_read
            .clone()
            .unwrap_or_else(|| by_email(email, &self.rows)))
    }

    async fn hash_password(
        &self,
        values: &mut Row,
        prevalidated: bool,
    ) -> Result<(), UserUpdateError> {
        self.record(Step::Hash { prevalidated });
        if let Some(error) = self.hash_error.clone() {
            return Err(error);
        }
        if let Some(JsonData::String(_)) = values.get("password") {
            values.insert(
                "password".to_owned(),
                JsonData::String(String::from("hashed")),
            );
            values.insert("password_reset_required".to_owned(), JsonData::Bool(true));
            values.insert("last_breach_check_at".to_owned(), JsonData::Null);
        }
        Ok(())
    }

    async fn prepare_metadata(
        &self,
        request: &Row,
        values: &mut Row,
        existing_metadata: &Row,
    ) -> Result<(), UserUpdateError> {
        self.record(Step::PrepareMetadata {
            metadata_sent: request.contains_key("metadata"),
        });
        if let Some(error) = self.metadata_error.clone() {
            return Err(error);
        }
        if self.metadata_passthrough && !values.contains_key("metadata") {
            values.insert(
                "metadata".to_owned(),
                JsonData::Object(existing_metadata.clone()),
            );
        }
        for (field, value) in &self.extra_values {
            values.insert(field.clone(), value.clone());
        }
        Ok(())
    }

    async fn upsert_object_permission(
        &self,
        values: &mut Row,
        existing_id: Option<&str>,
    ) -> Result<Option<String>, UserUpdateError> {
        self.record(Step::UpsertPermission {
            existing_id: existing_id.map(str::to_owned),
        });
        if let Some(error) = self.permission_error.clone() {
            return Err(error);
        }
        values.remove("object_permission");
        Ok(self.permission_id.clone())
    }

    async fn update_user(
        &self,
        user_id: &str,
        values: &Row,
    ) -> Result<Option<JsonData>, UserUpdateError> {
        self.record(Step::Update {
            user_id: user_id.to_owned(),
            values: values.clone(),
        });
        Ok(self.update_response.clone())
    }

    async fn insert_user(&self, values: &Row) -> Result<Option<JsonData>, UserUpdateError> {
        self.record(Step::Insert {
            values: values.clone(),
        });
        Ok(self.insert_response.clone())
    }

    async fn reread_user(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserUpdateError> {
        self.record(Step::Reread {
            user_id: user_id.to_owned(),
        });
        if self.reread_error {
            return Err(UserUpdateError::Plain(String::from("the reread failed")));
        }
        Ok(self.reread.clone())
    }

    async fn revoke_ui_sessions(&self, user_id: &str) -> Result<usize, UserUpdateError> {
        self.record(Step::Revoke {
            user_id: user_id.to_owned(),
        });
        if self.revoke_error {
            return Err(UserUpdateError::Plain(String::from(
                "the revocation failed",
            )));
        }
        Ok(1)
    }

    fn schedule_audit(&self, audit: UserUpdateAudit) -> Result<(), UserUpdateError> {
        self.record(Step::Audit {
            user_id: audit.user_id,
            changed_by: audit.changed_by,
            before_value: audit.before_value,
            after_value: audit.after_value,
        });
        if self.audit_error {
            return Err(UserUpdateError::Plain(String::from(
                "the audit sink failed",
            )));
        }
        Ok(())
    }

    async fn invalidate_spend(&self, user_id: &str) -> Result<(), UserUpdateError> {
        self.record(Step::InvalidateSpend {
            user_id: user_id.to_owned(),
        });
        if self.spend_error {
            return Err(UserUpdateError::Plain(String::from(
                "the spend counter failed",
            )));
        }
        Ok(())
    }

    async fn evict_user(&self, user_id: &str) -> Result<(), UserUpdateError> {
        self.record(Step::Evict {
            user_id: user_id.to_owned(),
        });
        if self.evict_error {
            return Err(UserUpdateError::Plain(String::from("the eviction failed")));
        }
        Ok(())
    }

    async fn delete_cache_key(&self, key: &str) -> Result<(), UserUpdateError> {
        self.record(Step::DeleteKey {
            key: key.to_owned(),
        });
        if self.failing_keys.contains(key) {
            return Err(UserUpdateError::Plain(String::from(
                "the cache delete failed",
            )));
        }
        Ok(())
    }
}
