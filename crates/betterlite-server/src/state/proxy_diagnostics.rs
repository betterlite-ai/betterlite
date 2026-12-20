use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_reporting::bug_report::environment::DOCKERENV_PATH;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;

use crate::api::proxy_diagnostics::BugReportNotices;

mod tests;

pub struct Slot {
    pub notices: Arc<BugReportNotices>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config) -> Self {
        Self {
            notices: Arc::new(BugReportNotices {
                enabled: !config.sections.bug_report_link.disabled,
                // the loaded document's own values, so safe_config_lines renders what a running proxy carries
                snapshot: ProxyConfigSnapshot {
                    config: config.document.values.clone(),
                    general_settings: config.document.general_settings.clone(),
                },
                dockerenv: PathBuf::from(DOCKERENV_PATH),
            }),
        }
    }
}
