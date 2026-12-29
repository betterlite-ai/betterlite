use std::sync::Arc;

use betterlite_models::reload::RuntimeRegistrations;
use betterlite_models::source::CatalogSnapshot;

use super::handle::RouterHandle;

pub struct RouterRegistrations {
    pub router: Arc<RouterHandle>,
}

impl RuntimeRegistrations for RouterRegistrations {
    fn reapply(&self, snapshot: &CatalogSnapshot) {
        if let Some(router) = self.router.get()
            && let Err(error) = router.follow(snapshot)
        {
            tracing::error!(%error, "could not reapply router registrations after catalog reload");
        }
    }
}
