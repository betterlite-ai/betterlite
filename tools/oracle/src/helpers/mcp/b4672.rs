use betterlite_mcp::auth::object_permission_hydration::reads::ObjectPermission;
use betterlite_mcp::tool_access::checks::{server_is_allowed, tool_is_granted};
use betterlite_mcp::ui_session::toolsets::restricts_mcp;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::json;
mod tests;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Tool {
        name: String,
        allowed: Option<Vec<String>>,
    },
    Server {
        name: String,
        allowed: Vec<String>,
    },
    Restricts {
        permission: Option<Box<ObjectPermission>>,
    },
}
pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let answer = match input {
            Input::Tool { name, allowed } => tool_is_granted(name, allowed.as_deref()),
            Input::Server { name, allowed } => server_is_allowed(allowed, name),
            Input::Restricts { permission } => restricts_mcp(permission.as_deref()),
        };
        Ok(json!(answer))
    }
}
