use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
pub(crate) struct Input {
    pub(crate) calls: Vec<Call>,
}

// one route call; the operation name stays out, since the path picks the route the payload goes to
#[derive(Deserialize)]
pub(crate) struct Call {
    pub(crate) path: String,
    pub(crate) body: Value,
    pub(crate) authorized: bool,
    pub(crate) counter_tokens: i64,
    pub(crate) compact_reply: Value,
    pub(crate) compact_failure: bool,
}
