use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_router_ports::completion_ports::routing::ToolCallViews;

use crate::proxy_logging::session_hooks::fields::caller_tool_calls;

pub(super) struct CallerToolCalls {
    pub(super) store: Arc<ToolCallStore>,
    pub(super) master_key: bool,
}

impl ToolCallViews for CallerToolCalls {
    fn view(&self, caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        caller_tool_calls(&self.store, self.master_key, caller)
    }
}
