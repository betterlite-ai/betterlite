mod tests;

use betterlite_config::collector::TracebackPolicy;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_db::spend_writer::{
    SpendWriterFailure, SpendWriterFailureSink, SpendWriterOperation,
};
use betterlite_logging::spend_error::log_spend_error;
use tokio::sync::watch;

// spend_log_error for the request writer: LiteLLM's line for the step that failed, with the error's text as the traceback.
pub struct SpendErrorLog {
    pub tracebacks: watch::Receiver<TracebackPolicy>,
}

impl SpendWriterFailureSink for SpendErrorLog {
    fn report(&self, failure: SpendWriterFailure<'_>) {
        let error = failure.error.to_string();
        let cost = failure.response_cost.map(|amount| amount.0.to_string());
        let response_cost = cost.as_deref().unwrap_or("None");
        let user_id = failure.user_id.unwrap_or("None");
        let end_user_id = failure.end_user_id.unwrap_or("None");
        let message = match failure.operation {
            SpendWriterOperation::UpdateDatabase => {
                // LiteLLM prints the token as the request carried it; the hash keeps a raw sk- key out of the log
                let hashed = failure.token.map(hash_token_if_needed);
                let token = hashed.as_deref().unwrap_or("None");
                let team_id = failure.team_id.unwrap_or("None");
                let org_id = failure.org_id.unwrap_or("None");
                format!(
                    "Spend tracking - update_database failed. Spend log insertion or daily transaction enqueue may not have completed for this request. response_cost={response_cost}, token={token}, user_id={user_id}, team_id={team_id}, org_id={org_id}, end_user_id={end_user_id}"
                )
            }
            SpendWriterOperation::KeyEnqueue => {
                format!("Update Key DB Call failed to execute - {error}")
            }
            SpendWriterOperation::UserEnqueue => format!(
                "Spend tracking - failed to enqueue user spend update. user_id={user_id}, end_user_id={end_user_id}, response_cost={response_cost} - {error}"
            ),
        };
        log_spend_error(&self.tracebacks, &message, Some(&error), None);
    }
}
