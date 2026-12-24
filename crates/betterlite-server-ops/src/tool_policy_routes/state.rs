use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::deadline::{StatementBounds, StatementCanceller};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use chrono::{DateTime, Utc};

// LiteLLM runs these statements without a deadline; the store bounds each one so a stuck query cannot pin a request forever.
pub const STATEMENT_DEADLINE: Duration = Duration::from_secs(5);

pub struct ToolPolicyState {
    pub store: Option<Arc<PostgresStore>>,
    // the lifespan's one serving reconnect, so a refresh retry shares the watchdog's cooldown; None without a startup database
    pub reconnect: Option<Arc<ServingReconnect>>,
    pub registry: Arc<Mutex<ToolPolicyRegistry>>,
    pub canceller: Box<dyn StatementCanceller>,
    pub deadline: Duration,
    pub now: fn() -> DateTime<Utc>,
}

impl ToolPolicyState {
    #[must_use]
    pub fn bounds(&self) -> StatementBounds<'_> {
        StatementBounds {
            deadline: self.deadline,
            canceller: self.canceller.as_ref(),
        }
    }
}
