use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::managed_resource_rows::files::ManagedFileTable;
use tokio::time::timeout;

use crate::api::batch_managed_records::error::ManagedFileLookupError;
use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

use super::result::RouteDiagnostic;

// the managed-file search _resolve_managed_input_file_storage_url makes, injected instead of a database handle
#[async_trait]
pub trait ManagedFileStorageLookup: Send + Sync {
    async fn find_by_unified_file_id(
        &self,
        unified_file_id: &str,
    ) -> Result<Option<ManagedFileTable>, ManagedFileLookupError>;
}

// _resolve_managed_input_file_storage_url: no database, a failed lookup or no usable url all fall back to the original id
#[must_use]
pub async fn resolve_managed_storage_url(
    files: Option<&dyn ManagedFileStorageLookup>,
    input_file_id: &str,
    deadline: Duration,
) -> (Option<String>, Vec<RouteDiagnostic>) {
    let Some(lookup) = files else {
        return (None, Vec::new());
    };
    let found = match timeout(deadline, lookup.find_by_unified_file_id(input_file_id)).await {
        Ok(Ok(found)) => found,
        Ok(Err(error)) => {
            let message =
                format!("create_batch: managed file lookup failed for {input_file_id}: {error}");
            return (
                None,
                vec![RouteDiagnostic {
                    level: DiagnosticLevel::Warning,
                    message,
                }],
            );
        }
        Err(_elapsed) => {
            let message = format!(
                "create_batch: managed file lookup failed for {input_file_id}: the lookup did not finish within {deadline:?}"
            );
            return (
                None,
                vec![RouteDiagnostic {
                    level: DiagnosticLevel::Warning,
                    message,
                }],
            );
        }
    };
    let url = found
        .and_then(|row| row.storage_url)
        .filter(|url| !url.is_empty());
    (url, Vec::new())
}
