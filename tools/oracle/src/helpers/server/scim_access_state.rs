use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::scim_access_reconciliation::active::scim_active_value;
use betterlite_server_management::scim_access_reconciliation::key_blocks::key_was_scim_blocked;
use serde::Deserialize;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum Input {
    Active {
        #[serde(default)]
        metadata: Option<Payload>,
    },
    UserActive {
        user: Box<LiteLLMUserTable>,
    },
    KeyWasScimBlocked {
        #[serde(default)]
        metadata: Option<Payload>,
    },
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let answer = match input {
            Input::Active { metadata } => scim_active_value(metadata.as_ref()),
            Input::UserActive { user } => scim_active_value(user.metadata.as_ref()),
            Input::KeyWasScimBlocked { metadata } => Some(key_was_scim_blocked(metadata.as_ref())),
        };
        serde_json::to_value(answer).or_config_error()
    }
}
