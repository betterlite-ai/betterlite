use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;

use crate::audit::service::AuditService;
use crate::team_member_identity::error::TeamMemberIdentityError;
use crate::team_membership_effects::audit as effects_audit;
use crate::team_membership_effects::audit::TeamMembershipAudit;
use crate::user_bulk_delete::audit::user_row_dump;

// _schedule_team_member_add_audit_logs: the users the add wrote and the roster before and after it
pub struct MemberAddAudit<'audit> {
    pub team_id: &'audit str,
    pub team_alias: Option<&'audit str>,
    pub updated_users: &'audit [LiteLLMUserTable],
    pub existing_user_ids: &'audit BTreeSet<String>,
    pub before_members: &'audit [Member],
    pub after_members: &'audit [Member],
    pub caller: &'audit CallerIdentity,
    pub litellm_proxy_admin_name: Option<&'audit str>,
}

// ast-grep-ignore: no-long-names - LiteLLM's function name, so every route task that calls it reads the same as its Python
pub fn schedule_team_member_add_audit_logs(
    service: &Arc<AuditService>,
    spawner: &Arc<dyn AuditTaskSpawner>,
    entry: &MemberAddAudit<'_>,
) -> Result<(), TeamMemberIdentityError> {
    if !service.settings.config.is_audit_logging_enabled(None) {
        return Ok(());
    }
    for user in entry.updated_users {
        if entry.existing_user_ids.contains(&user.user_id) {
            continue;
        }
        schedule_created_user(
            service,
            spawner,
            user,
            entry.caller,
            entry.litellm_proxy_admin_name,
        )?;
    }
    // ast-grep-ignore: no-long-names - B10140's scheduler keeps LiteLLM's name
    effects_audit::schedule_team_membership_audit_log(
        service,
        spawner,
        &TeamMembershipAudit {
            team_id: entry.team_id,
            team_alias: entry.team_alias,
            before_members: entry.before_members,
            after_members: entry.after_members,
            caller: entry.caller,
            litellm_proxy_admin_name: entry.litellm_proxy_admin_name,
        },
    )
    .map_err(TeamMemberIdentityError::Audit)
}

// create_object_audit_log(action="created", table_name=USER_TABLE_NAME) for a user the add just inserted
fn schedule_created_user(
    service: &Arc<AuditService>,
    spawner: &Arc<dyn AuditTaskSpawner>,
    user: &LiteLLMUserTable,
    caller: &CallerIdentity,
    admin_name: Option<&str>,
) -> Result<(), TeamMemberIdentityError> {
    let after_value = user_row_dump(user).map_err(TeamMemberIdentityError::Payload)?;
    let shared_service = Arc::clone(service);
    let audit_caller = caller.clone();
    let object_id = user.user_id.clone();
    let owned_admin_name = admin_name.map(str::to_owned);
    let task: AuditCallbackFuture = Box::pin(async move {
        shared_service
            .create_object_audit_log(ObjectAuditLog {
                object_id: &object_id,
                action: AuditAction::Created,
                litellm_changed_by: None,
                caller: &audit_caller,
                litellm_proxy_admin_name: owned_admin_name.as_deref(),
                table_name: AuditTable::User,
                before_value: None,
                after_value: Some(&after_value),
            })
            .await;
    });
    spawner.spawn(task);
    Ok(())
}
