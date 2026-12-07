use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::team_delete::fixtures::run::{Outcome, run};
use betterlite_server_management::team_delete::fixtures::world::Spec;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Spec;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let outcome: Outcome = runtime.block_on(run(input)).or_value_error()?;
        Ok(serde_json::to_value(outcome)?)
    }
}
