mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestCounts {
    pub total: i64,
    pub completed: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct BatchCostStatus<'batch> {
    pub status: &'batch str,
    pub output_file_id: Option<&'batch str>,
    pub request_counts: Option<RequestCounts>,
}

// _COMPLETED_BATCH_STATUSES
const COMPLETED_STATUSES: [&str; 2] = ["completed", "complete"];

// _TERMINAL_BATCH_STATUSES = _COMPLETED_BATCH_STATUSES | {"failed", "cancelled", "expired"}
const TERMINAL_STATUSES: [&str; 5] = ["completed", "complete", "failed", "cancelled", "expired"];

// batch_cost_is_final: a terminal batch is charged unless it completed with no output file and every request failing
#[must_use]
pub fn batch_cost_is_final(batch: BatchCostStatus<'_>) -> bool {
    if !TERMINAL_STATUSES.contains(&batch.status) {
        return false;
    }
    if !COMPLETED_STATUSES.contains(&batch.status) || batch.output_file_id.is_some() {
        return true;
    }
    batch
        .request_counts
        .is_some_and(|counts| counts.total > 0 && counts.completed == 0)
}
