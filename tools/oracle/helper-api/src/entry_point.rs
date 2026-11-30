use serde::{Deserialize, Serialize};

// The value picks which LiteLLM entry point a case calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryPoint {
    #[default]
    Sync,
    Async,
}

mod tests;
