pub(crate) use betterlite_server_management::member_router_writes::fixtures::scenario::outcome::ErrorView;
use serde::{Deserialize, Serialize};

// an allowed inference, or the HTTPException shape a refusal becomes
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Failed { error: ErrorView },
}
