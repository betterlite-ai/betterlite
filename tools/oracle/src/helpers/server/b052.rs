use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::virtual_key_auth::oracle_support::{ObserveInput, observe};
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;

#[derive(Deserialize)]
pub(crate) struct Input {
    scenarios: Vec<ObserveInput>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let answers = input
            .scenarios
            .iter()
            .map(|scenario| runtime.block_on(observe(scenario.clone())).or_value_error())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"scenarios": answers}))
    }
}
