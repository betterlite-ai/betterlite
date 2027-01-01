use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::details::{ResponseDetails, ResponseStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;

use super::calls::{VideoRouterCalls, VideoRouterError};
use super::types::VideoCallArgs;
use crate::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};

pub const USER_CONFIG: &str = "user_config";

pub type VideoUserPorts = dyn UserRouterPorts<dyn VideoRouterCalls>;

// the routes answer a mapped router failure with its class, so a refusal keeps its 400 or 500 there
impl From<UserConfigRefusal> for VideoRouterError {
    fn from(refusal: UserConfigRefusal) -> Self {
        let rendered = refusal.to_string();
        let class = match refusal {
            UserConfigRefusal::Invalid {
                message: detail,
                param,
            } => ErrorClass::BadRequest(Box::new(ResponseDetails {
                message: detail,
                model: None,
                provider: None,
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: param,
                body_code: None,
                status: ResponseStatus::default(),
            })),
            UserConfigRefusal::Build(reason) => {
                ErrorClass::InternalServer(Box::new(ErrorContext {
                    message: reason,
                    model: None,
                    provider: None,
                    max_retries: None,
                    num_retries: None,
                    body_type: None,
                    body_param: None,
                    body_code: None,
                }))
            }
        };
        Self::Mapped {
            class,
            message: rendered,
        }
    }
}

// _route_user_config_request pops user_config, builds a Router from it and calls it with the rest of the data
pub async fn user_calls(
    users: &VideoUserPorts,
    args: &mut VideoCallArgs,
) -> Result<Arc<dyn VideoRouterCalls>, VideoRouterError> {
    args.specific_deployment = false;
    let document = args.fields.remove(USER_CONFIG).unwrap_or(JsonValue::Null);
    let config = serde_json::from_value::<Json>(document).map_err(|error| {
        VideoRouterError::from(UserConfigRefusal::Invalid {
            message: format!("user_config is not valid JSON: {error}"),
            param: Some(USER_CONFIG.to_owned()),
        })
    })?;
    Ok(users.for_config(config).await?)
}
