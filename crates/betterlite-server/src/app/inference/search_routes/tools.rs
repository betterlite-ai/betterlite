use std::sync::Arc;

use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_server_ops::search_call_routes::ports::{SearchToolSource, SearchToolSourceError};

use crate::proxy_router::handle::RouterHandle;

// B8275's tool source over the proxy's llm_router slot, read per request so a database sync's new list shows at once
pub struct RouterSearchTools {
    pub router: Arc<RouterHandle>,
}

impl SearchToolSource for RouterSearchTools {
    // no router yet lists no tools, so GET /v1/search/tools answers data: [] and never a 500
    fn entries(&self) -> Result<Arc<[SearchToolEntry]>, SearchToolSourceError> {
        Ok(self
            .router
            .get()
            .map_or_else(Arc::default, |router| router.search_tools.entries()))
    }
}
