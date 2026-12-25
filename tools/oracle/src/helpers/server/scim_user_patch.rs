use betterlite_db::identity_rows::Payload;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::scim_user_patch::projection::apply_patch;
use betterlite_server_management::scim_records::patch::Patch;
use serde::Deserialize;

pub(crate) struct Op;

#[derive(Deserialize)]
pub(crate) struct Input {
    teams: Vec<String>,
    metadata: Payload,
    patch: Patch,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let changes =
            apply_patch(input.metadata.clone(), &input.teams, &input.patch).or_value_error()?;
        serde_json::to_value(changes).or_config_error()
    }
}
