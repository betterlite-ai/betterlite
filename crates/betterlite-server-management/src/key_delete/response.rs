use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use serde::Serialize;

// delete_verification_tokens' dict: the admin count mirrors delete_data's {"deleted_keys": n}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteResponse {
    pub deleted_keys: DeletedKeys,
    pub failed_tokens: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum DeletedKeys {
    Count { deleted_keys: u64 },
    Tokens(Vec<Option<String>>),
}

// the rows the deleted-key hook receives, plus the request echo /key/delete answers
#[derive(Debug)]
pub struct DeleteOutcome {
    pub echo: Vec<String>,
    pub rows: Vec<LiteLLMVerificationToken>,
    pub response: DeleteResponse,
}
