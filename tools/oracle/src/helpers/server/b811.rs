use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::team_delete::fixtures::run::run;
use betterlite_server_management::team_delete::fixtures::world::Spec;
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Spec;

    fn run(input: &Self::Input) -> HelperResult {
        let mut builder = Builder::new_current_thread();
        let runtime = builder.enable_all().build()?;
        Ok(serde_json::to_value(
            runtime.block_on(run(input)).or_value_error()?,
        )?)
    }
}
