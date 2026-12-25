use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_auth::admitted_user::TeamLimits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access::TeamRpmLimits;
use tracing::warn;

use super::live::LiveAccess;

type LimitsFuture<'call> = Pin<Box<dyn Future<Output = Option<TeamRpmLimits>> + Send + 'call>>;

// B10126's TeamLimits: the reload's only edge back to McpAccess, which it reaches through a fresh view per call
pub struct ServerTeamLimits {
    pub access: Arc<LiveAccess>,
}

impl TeamLimits for ServerTeamLimits {
    fn team_rpm_limits(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Option<TeamRpmLimits>> + Send {
        self.limits(auth)
    }
}

impl ServerTeamLimits {
    // boxed: the limits walk reaches the delegated reload again, whose future would otherwise contain itself
    fn limits<'call>(&'call self, auth: &'call UserAPIKeyAuth) -> LimitsFuture<'call> {
        Box::pin(async move {
            let found = self.access.parts().await;
            let parts = match found {
                Ok(ready) => ready,
                Err(error) => {
                    warn!(
                        "Failed to resolve per-team MCP rpm limits for admitted subject: {error}"
                    );
                    return None;
                }
            };
            let models = parts.models();
            let budgets = parts.budgets(&models);
            let access = parts.access(&budgets);
            Box::pin(access.admitted_subject_team_rpm_limits(auth)).await
        })
    }
}
