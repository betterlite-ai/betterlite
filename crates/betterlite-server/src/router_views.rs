use std::sync::Arc;

use crate::proxy_router::handle::RouterHandle;

#[cfg(test)]
mod tests;
pub mod view;

use view::RouterView;

// The proxy's router slot as the routes, hooks and loggers read it: no view until a router is installed.
pub struct RouterViews {
    handle: Arc<RouterHandle>,
}

impl RouterViews {
    #[must_use]
    pub const fn new(handle: Arc<RouterHandle>) -> Self {
        Self { handle }
    }

    #[must_use]
    pub fn current(&self) -> Option<RouterView> {
        self.handle.get().map(RouterView::new)
    }
}
