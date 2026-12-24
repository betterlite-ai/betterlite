use betterlite_models::decisions::Json;

use crate::member_request_contracts::{MemberContractError, field, json_object};

// DeleteUserRequest: user_ids is the one required field, and extra fields are ignored as pydantic does
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteUserRequest {
    pub user_ids: Vec<String>,
}

impl DeleteUserRequest {
    pub fn from_value(value: &Json) -> Result<Self, MemberContractError> {
        let object = json_object(value)?;
        let user_ids: Vec<String> = field(object, "user_ids", &Json::Null)?;
        Ok(Self { user_ids })
    }
}
