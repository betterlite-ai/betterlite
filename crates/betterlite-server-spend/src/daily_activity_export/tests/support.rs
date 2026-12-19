use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_db::daily_activity_contracts::{DailyActivityScope, ExportType};

use crate::daily_activity_export::stream::{ExportRepository, ExportRowStream};

use super::sample_row;

// A repository that counts every page read, so a dropped body can be shown to stop the queries.
pub(super) struct CountingRepository {
    pub(super) counter: Arc<AtomicUsize>,
    pub(super) rows: usize,
}

impl ExportRepository for CountingRepository {
    fn export_rows(
        self: Arc<Self>,
        _scope: DailyActivityScope,
        _export_type: ExportType,
    ) -> ExportRowStream {
        let counter = Arc::clone(&self.counter);
        let rows = self.rows;
        Box::pin(async_stream::stream! {
            let mut index = 0_usize;
            while index < rows {
                counter.fetch_add(1, Ordering::SeqCst);
                yield Ok(sample_row(&format!("row-{index}")));
                index = index.saturating_add(1);
            }
        })
    }
}
