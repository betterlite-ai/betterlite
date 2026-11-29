use std::sync::Arc;

use crate::proxy_router::handle::RouterHandle;

mod tests;
pub mod view;

// The proxy's router slot as the routes, hooks and loggers read it: no view until a router is installed.
pub struct RouterViews {
    pub handle: Arc<RouterHandle>,
}
