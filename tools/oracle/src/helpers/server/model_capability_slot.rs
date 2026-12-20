use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::model_capability_slot::fixtures::scenario::{Input, run};
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        let report = runtime
            .block_on(run(input))
            .map_err(|error| failure(error.to_string()))?;
        serde_json::to_value(report).map_err(|error| failure(error.to_string()))
    }
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "SlotFixture".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
