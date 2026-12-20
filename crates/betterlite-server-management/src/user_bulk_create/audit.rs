use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_base::key_fields::error::DecodeError;

use crate::audit::service::AuditService;
use crate::bulk_user_write::bounded::bounded;
use crate::bulk_user_write::contracts::{BULK_NEW_USER_CONCURRENCY, PreparedUser};

use super::error::CreateError;
use super::ports::{AuditRow, Collaborators};

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("the created user audit cannot be encoded")]
    Encode(#[from] serde_json::Error),
    #[error("the created user audit was refused")]
    Refused,
    #[error("{0}")]
    Decode(#[from] DecodeError),
}

pub struct AuditContext<'context> {
    pub sink: &'context dyn CreationAudit,
    pub caller: &'context CallerIdentity,
    pub admin_name: &'context str,
}

#[async_trait]
pub trait CreationAudit: Send + Sync {
    async fn created(
        &self,
        user: &AuditRow,
        caller: &CallerIdentity,
        admin_name: &str,
    ) -> Result<(), AuditError>;
}

#[async_trait]
impl CreationAudit for AuditService {
    async fn created(
        &self,
        user: &AuditRow,
        caller: &CallerIdentity,
        admin_name: &str,
    ) -> Result<(), AuditError> {
        let mut fields = to_object(user)?;
        fields.retain(|_, value| !matches!(value, JsonData::Null));
        let after = serde_json::to_string(&fields)?;
        self.create_object_audit_log(ObjectAuditLog {
            object_id: &user.user_id,
            action: AuditAction::Created,
            litellm_changed_by: caller.user_id.as_deref(),
            caller,
            litellm_proxy_admin_name: Some(admin_name),
            table_name: AuditTable::User,
            before_value: None,
            after_value: Some(&after),
        })
        .await;
        Ok(())
    }
}

pub async fn write_audits<B>(
    backend: &B,
    context: &AuditContext<'_>,
    created: &[PreparedUser],
) -> Result<(), CreateError<B::Error>>
where
    B: Collaborators,
{
    if created.is_empty() {
        return Ok(());
    }
    let mut ids: Vec<String> = created
        .iter()
        .map(|user| user.row.user_id.clone())
        .collect();
    ids.sort();
    let rows = backend
        .audit_rows(&ids)
        .await
        .map_err(CreateError::Collaborator)?;
    let outcomes = bounded(
        BULK_NEW_USER_CONCURRENCY,
        rows.iter()
            .map(|row| {
                context
                    .sink
                    .created(row, context.caller, context.admin_name)
            })
            .collect(),
    )
    .await;
    warn_failures(outcomes);
    Ok(())
}

fn warn_failures(outcomes: Vec<Result<(), AuditError>>) {
    for outcome in outcomes {
        if let Err(error) = outcome {
            let kind = match error {
                AuditError::Encode(_) | AuditError::Decode(_) => "ValidationError",
                AuditError::Refused => "RuntimeError",
            };
            tracing::warn!(
                error = kind,
                "Unable to create audit log for user on /user/bulk_new"
            );
        }
    }
}
