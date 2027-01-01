use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};

use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_calls::realtime_executors::credential_order::load_credentials;
use crate::state::ServerState;

// async_get_available_deployment over the request kwargs, then the row's litellm_credential_name, as _update_kwargs_with_deployment reads it
pub(crate) async fn routed_row(
    state: &ServerState,
    calls: &RouterCalls,
    model: &str,
    request: &RequestMap,
    caller: Option<&UserAPIKeyAuth>,
) -> Result<Deployment, RouterError> {
    let selection = Selection(model, &Json::Null, None, request, caller, None);
    let mut row = calls.completion.parts.routing.select(&selection).await?;
    load_credentials(state, &mut row.litellm_params);
    Ok(row)
}

// the router attempt's kwargs for the row, resolved as the router's own chat attempt resolves them
pub(crate) fn row_deployment(
    calls: &RouterCalls,
    litellm_params: &JsonObject,
    model_info: &JsonObject,
) -> Result<ChatDeployment, CallError> {
    let mut request = litellm_params.clone();
    request.insert("model_info".to_owned(), Json::Object(model_info.clone()));
    calls.picker.pick(&request)
}
