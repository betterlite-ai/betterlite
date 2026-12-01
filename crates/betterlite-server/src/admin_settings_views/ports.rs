use betterlite_config::sections::alert_settings::types::SlackAlertingArgs;

use crate::proxy_logging::state::ProxyLogging;

// the running proxy's Slack alerting arguments, read per request so a config reload shows on the next call
pub trait AlertingArgsSource: Send + Sync {
    #[must_use]
    fn current_alerting_args(&self) -> SlackAlertingArgs;
}

impl AlertingArgsSource for ProxyLogging {
    fn current_alerting_args(&self) -> SlackAlertingArgs {
        self.alerting_args()
    }
}
