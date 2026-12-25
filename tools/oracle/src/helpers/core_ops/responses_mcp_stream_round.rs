mod drive;
#[path = "responses_mcp_stream_round/fixtures/scenario.rs"]
mod scenario;
mod state;

use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde_json::Value;
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = scenario::Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let views = input
            .scenarios
            .iter()
            .map(|scenario| drive::run_scenario(&runtime, input.operation, scenario))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Value::Array(views))
    }
}
