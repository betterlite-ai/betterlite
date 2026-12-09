use std::mem::take;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use betterlite_db::daily_activity_contracts::{DailyActivityScope, ExportRow, ExportType};
use futures_util::stream;

use super::stream::{ExportFailure, ExportRepository, ExportRowStream};

// A repository that yields a fixed list of rows, so the route reads rows without a database.
pub struct ScriptedRepository {
    rows: Mutex<Vec<Result<ExportRow, ExportFailure>>>,
}

impl ScriptedRepository {
    #[must_use]
    pub const fn new(rows: Vec<Result<ExportRow, ExportFailure>>) -> Self {
        Self {
            rows: Mutex::new(rows),
        }
    }
}

impl ExportRepository for ScriptedRepository {
    fn export_rows(
        self: Arc<Self>,
        _scope: DailyActivityScope,
        _export_type: ExportType,
    ) -> ExportRowStream {
        let rows = {
            let mut guard = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
            take(&mut *guard)
        };
        Box::pin(stream::iter(rows))
    }
}
