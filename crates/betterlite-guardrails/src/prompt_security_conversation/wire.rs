use serde::Deserialize;

use crate::guardrail_message_scope::Object;
use crate::prompt_security_files::wire::Action;

#[derive(Debug, Default, Deserialize)]
pub struct Verdict {
    pub action: Option<Action>,
    pub violations: Option<Vec<String>>,
    pub modified_messages: Option<Vec<Object>>,
    pub modified_text: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ResultSides {
    pub prompt: Option<Verdict>,
    pub response: Option<Verdict>,
}

#[derive(Debug, Deserialize)]
pub struct Reply {
    pub result: Option<ResultSides>,
}
