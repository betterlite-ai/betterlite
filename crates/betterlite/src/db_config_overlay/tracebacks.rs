use std::collections::BTreeMap;

use betterlite_config::collector::{TracebackPolicy, load_spend_traceback_policy};
use tokio::sync::watch;

pub const TRACEBACKS_VARIABLE: &str = "LITELLM_SUPPRESS_SPEND_LOG_TRACEBACKS";

// spend_log_error_logger reads the variable fresh on every spend error, so each environment write sends the policy it now gives
pub fn follow_tracebacks(
    sender: &watch::Sender<TracebackPolicy>,
    environment: &BTreeMap<String, String>,
) {
    let value = environment.get(TRACEBACKS_VARIABLE).map(String::as_str);
    let policy = match load_spend_traceback_policy(value) {
        Ok(policy) => policy,
        Err(error) => {
            // str_to_bool answers True only for true, so any other text leaves the tracebacks on
            tracing::warn!(
                %error,
                "{TRACEBACKS_VARIABLE} is not a bool, so spend log tracebacks stay on"
            );
            TracebackPolicy { suppress: false }
        }
    };
    sender.send_replace(policy);
}
