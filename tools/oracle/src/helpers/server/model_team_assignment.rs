use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::model_team_assignment::team_update::get_public_model_name;
use betterlite_server_management::model_team_assignment::types::{
    StoredDeployment, UpdateDeployment,
};
use serde::Deserialize;

pub(crate) struct Op;

// _get_public_model_name's two arguments as the caller sends them: the patch body and the stored row.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    patch: UpdateDeployment,
    db_model: StoredDeployment,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        serde_json::to_value(get_public_model_name(&input.patch, &input.db_model)).or_value_error()
    }
}
