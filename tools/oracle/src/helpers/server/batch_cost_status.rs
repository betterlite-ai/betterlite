use betterlite_core::cost::batch_status::{BatchCostStatus, RequestCounts, batch_cost_is_final};
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Counts {
    total: i64,
    completed: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    status: String,
    #[serde(default)]
    output_file_id: Option<String>,
    #[serde(default)]
    request_counts: Option<Counts>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let counts = input.request_counts.as_ref().map(|counts| RequestCounts {
            total: counts.total,
            completed: counts.completed,
        });
        let is_final = batch_cost_is_final(BatchCostStatus {
            status: &input.status,
            output_file_id: input.output_file_id.as_deref(),
            request_counts: counts,
        });
        serde_json::to_value(is_final).or_value_error()
    }
}

mod tests;
