use betterlite_config::sections::audit_events::Settings;
use betterlite_server_management::user_bulk_update::error::BulkError;

pub(super) fn check_callbacks(settings: &Settings) -> Result<(), BulkError> {
    if settings.is_audit_logging_enabled(None) && !settings.audit_log_callbacks.is_empty() {
        return Err(BulkError::HttpError {
            status: 500,
            message: format!(
                "audit_log_callbacks cannot be delivered by this route: {}",
                settings.audit_log_callbacks.join(", ")
            ),
        });
    }
    Ok(())
}

mod tests;
