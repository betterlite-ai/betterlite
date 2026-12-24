use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::password_login::fixtures::scenario::{Scenario, run};
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Scenario;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let outcome = runtime.block_on(run(input)).or_value_error()?;
        serde_json::to_value(outcome).or_value_error()
    }
}
