use std::sync::Arc;

use betterlite_server_ops::periodic_reloads::PeriodicReloadChecks;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;

use super::super::super::inputs::CurrentGeneralSettings;
use super::super::adapters::RowsAdapter;
use super::super::ports::ReloadRowsPort;
use crate::job_scheduler::JobFn;

pub(in crate::background_jobs::bodies) fn periodic_reload_job(
    reloads: Arc<PeriodicReloads>,
    sources: ReloadSources,
    rows: Arc<dyn ReloadRowsPort>,
    settings: CurrentGeneralSettings,
) -> JobFn {
    Arc::new(move || {
        let tick_reloads = Arc::clone(&reloads);
        let tick_sources = sources.clone();
        let tick_rows = Arc::clone(&rows);
        let tick_settings = Arc::clone(&settings);
        Box::pin(async move {
            let checks = PeriodicReloadChecks {
                reloads: tick_reloads,
                sources: tick_sources,
            };
            let rows_adapter = RowsAdapter(tick_rows);
            let general_settings = tick_settings().await;
            checks
                .check_periodic_reloads(&rows_adapter, &general_settings)
                .await;
        })
    })
}
