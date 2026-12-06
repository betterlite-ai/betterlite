use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_admission::input::{CentralChecksGate, CommonChecksRun};
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_config::sections::central_auth_checks::Settings;

use super::rule::CentralAuthChecksRule;
use super::{ChecksFacts, run_checks};

// the checks inside the admission order, over the rule the admission inserted and the request it carries
pub(crate) struct ProductionGate {
    pub(crate) rule: Arc<CentralAuthChecksRule>,
    pub(crate) settings: Arc<Settings>,
    pub(crate) database: bool,
}

#[async_trait]
impl CentralChecksGate for ProductionGate {
    async fn run(&self, request: CommonChecksRun<'_>) -> Result<(), CentralChecksError> {
        let facts = ChecksFacts {
            route: request.route,
            method: request.method,
            headers: request.headers,
            query: request.query,
            settings: &self.settings,
            database: self.database,
            force_virtual_key_checks: request.force_virtual_key_checks,
        };
        run_checks(&self.rule, request.token, request.body, &facts).await
    }
}
