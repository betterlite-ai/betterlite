use std::sync::Arc;

use crate::proxy_router::handle::RouterHandle;

use self::view::RouterView;

mod tests;
pub mod view;

// The proxy's router slot as the routes, hooks and loggers read it: no view until a router is installed.
pub struct RouterViews {
    pub handle: Arc<RouterHandle>,
}

impl RouterViews {
    // The installed router's view, or none while the handle is still empty.
    #[must_use]
    pub fn current(&self) -> Option<RouterView> {
        if let Some(router) = self.handle.get() {
            return Some(RouterView { router });
        }
        None
    }
}
