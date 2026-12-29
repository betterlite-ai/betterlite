use std::sync::Arc;

use betterlite_models::reload::{AdoptionFailure, RuntimeRegistrations};
use betterlite_models::source::CatalogSnapshot;
use betterlite_server_ops::periodic_reloads::sources::CatalogTarget;
use tokio::sync::Mutex;

use super::handle::RouterHandle;

pub struct RouterRegistrations {
    pub router: Arc<RouterHandle>,
}

impl From<RouterRegistrations> for CatalogTarget {
    fn from(replay: RouterRegistrations) -> Self {
        Self {
            current: replay.router.cost_store(),
            registrations: Arc::new(replay),
        }
    }
}

impl RuntimeRegistrations for RouterRegistrations {
    fn reconcile_lock(&self) -> Option<&Mutex<()>> {
        Some(&self.router.reconcile_lock)
    }

    fn reapply(&self, snapshot: &CatalogSnapshot) -> Result<(), AdoptionFailure> {
        if let Some(router) = self.router.get()
            && let Err(error) = router.follow(snapshot)
        {
            tracing::error!(%error, "could not reapply router registrations after catalog reload");
            return Err(AdoptionFailure::Replay {
                source: Arc::new(error),
            });
        }
        Ok(())
    }
}
