use std::error::Error;
use std::future::Future;

use betterlite_db::encryption_scan::report::MigrationReport;
use tokio_util::task::TaskTracker;

// The two calls B061's migration service exposes; the route owns neither the scan nor the walkers.
pub trait MigrationService {
    type Error: Error + Send + 'static;

    fn migrate(
        &self,
        dry_run: bool,
        actor: Option<&str>,
        tasks: &TaskTracker,
    ) -> impl Future<Output = Result<MigrationReport, Self::Error>> + Send;

    fn check(
        &self,
        tasks: &TaskTracker,
    ) -> impl Future<Output = Result<MigrationReport, Self::Error>> + Send;
}
