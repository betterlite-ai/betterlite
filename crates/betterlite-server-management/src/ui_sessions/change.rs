use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::password_policy::Settings;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::sink::ObjectAuditLog;
use secrecy::ExposeSecret as _;

use super::error::UiSessionError;
use super::ports::{BreachScreening, PasswordHashing, UiSessionAudit, UserPasswords};
use super::revoke::{Revocation, revoke_ui_session_keys};
use super::session_kind::CallerFields;
use crate::password_policy::strength;
use crate::proxy_request_contracts::user::{ChangePasswordRequest, ChangePasswordResponse};

// The audit signal carries the field name only, never a password value.
pub const PASSWORD_CHANGED_AUDIT_VALUES: &str = r#"{"fields_changed": ["password"]}"#;
pub const PASSWORD_CHANGED_MESSAGE: &str = "Password updated successfully.";

pub struct ChangePasswordDeps<'a> {
    pub passwords: Option<&'a dyn UserPasswords>,
    pub revocation: Revocation<'a>,
    pub hasher: &'a dyn PasswordHashing,
    pub policy: &'a Settings,
    pub breach: &'a dyn BreachScreening,
    pub audit: Option<&'a dyn UiSessionAudit>,
}

// POST /user/password/change, in LiteLLM's order: database, session kind, identity, stored row,
// current password, equality, policy, breach, one write, best-effort revocation, audit.
pub async fn change_password(
    deps: &ChangePasswordDeps<'_>,
    caller: &UserAPIKeyAuth,
    request: &ChangePasswordRequest,
) -> Result<ChangePasswordResponse, UiSessionError> {
    let Some(passwords) = deps.passwords else {
        return Err(UiSessionError::DatabaseNotConnected);
    };
    let fields = CallerFields::from_auth(caller)?;
    if !fields.is_password_login_session()? {
        return Err(UiSessionError::NotPasswordSession);
    }
    let Some(user_id) = fields.user_id.clone() else {
        return Err(UiSessionError::MissingIdentity);
    };
    let Some(stored) = passwords.stored_password(&user_id).await? else {
        return Err(UiSessionError::MissingPassword);
    };
    verify_new_password(deps, request, &stored).await?;
    let hash = deps.hasher.hash(&request.new_password).await?;
    passwords.write_password(&user_id, &hash).await?;
    let keep_token = fields
        .token
        .as_ref()
        .map(|token| token.expose_secret().to_owned());
    revoke_ui_session_keys(
        &deps.revocation,
        caller,
        &user_id,
        keep_token.as_deref(),
        None,
    )
    .await;
    tracing::info!("Password changed via /user/password/change for user_id={user_id}");
    record_password_change(deps, &fields, &user_id).await;
    Ok(ChangePasswordResponse {
        user_id,
        message: PASSWORD_CHANGED_MESSAGE.to_owned(),
    })
}

async fn verify_new_password(
    deps: &ChangePasswordDeps<'_>,
    request: &ChangePasswordRequest,
    stored: &str,
) -> Result<(), UiSessionError> {
    if !deps.hasher.verify(&request.current_password, stored).await {
        return Err(UiSessionError::WrongCurrentPassword);
    }
    if request.new_password.expose_secret() == request.current_password.expose_secret() {
        return Err(UiSessionError::SamePassword);
    }
    strength::validate(&request.new_password, deps.policy)?;
    deps.breach
        .validate_not_breached(&request.new_password)
        .await?;
    Ok(())
}

async fn record_password_change(
    deps: &ChangePasswordDeps<'_>,
    fields: &CallerFields,
    user_id: &str,
) {
    let Some(audit) = deps.audit else {
        return;
    };
    let identity = fields.identity();
    audit
        .create_object_audit_log(ObjectAuditLog {
            object_id: user_id,
            action: AuditAction::Updated,
            litellm_changed_by: None,
            caller: &identity,
            litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
            table_name: AuditTable::User,
            before_value: None,
            after_value: Some(PASSWORD_CHANGED_AUDIT_VALUES),
        })
        .await;
}
