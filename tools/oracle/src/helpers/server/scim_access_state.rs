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
        match input {
            Input::Active { metadata } => active_answer(metadata.as_ref()),
            Input::UserActive { user } => active_answer(user.metadata.as_ref()),
            Input::KeyWasScimBlocked { metadata } => {
                serde_json::to_value(key_was_scim_blocked(metadata.as_ref())).or_config_error()
            }
        }
    }
}

fn active_answer(metadata: Option<&Payload>) -> HelperResult {
    serde_json::to_value(scim_active_value(metadata)).or_config_error()
}
