use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;

use crate::api::container_router_calls::types::{
    ContainerCallError, ContainerRouterError, ContainerSdkError,
};
use crate::api::user_router_ports::UserConfigRefusal;
use crate::dispatch::error::DispatchError;

// the status _handle_llm_api_exception answers for an error with no usable status_code
const INTERNAL_STATUS: u16 = 500;

type Answer = (u16, Option<String>, Option<String>, String);

#[derive(Debug, thiserror::Error)]
pub enum ContainerEntryError {
    #[error(transparent)]
    Call(#[from] ContainerCallError),
    #[error(transparent)]
    NotFound(#[from] ProxyModelNotFoundError),
}

impl ContainerEntryError {
    // the mapped exception behind the failure, when the SDK or the router raised one
    #[must_use]
    pub const fn class(&self) -> Option<&ErrorClass> {
        match self {
            Self::Call(
                ContainerCallError::Router(ContainerRouterError::Class(class))
                | ContainerCallError::Sdk(ContainerSdkError::Class(class)),
            ) => Some(class),
            Self::Call(
                ContainerCallError::Router(ContainerRouterError::Refused { .. })
                | ContainerCallError::Sdk(ContainerSdkError::Argument { .. })
                | ContainerCallError::Unavailable(_)
                | ContainerCallError::UserConfig(_),
            )
            | Self::NotFound(_) => None,
        }
    }

    // the Dispatch path's route-shaped answer, with the status and type the exception carries
    #[must_use]
    pub fn rejected(&self) -> DispatchError {
        let (status, error_type, param, message) = match self {
            Self::NotFound(error) => (
                ProxyModelNotFoundError::STATUS.as_u16(),
                None,
                None,
                error.detail.error.clone(),
            ),
            Self::Call(
                ContainerCallError::Router(ContainerRouterError::Class(class))
                | ContainerCallError::Sdk(ContainerSdkError::Class(class)),
            ) => class_answer(class),
            Self::Call(
                error @ (ContainerCallError::Router(ContainerRouterError::Refused { .. })
                | ContainerCallError::Sdk(ContainerSdkError::Argument { .. })
                | ContainerCallError::Unavailable(_)),
            ) => (INTERNAL_STATUS, None, None, error.to_string()),
            Self::Call(ContainerCallError::UserConfig(refusal)) => {
                let param = match refusal {
                    UserConfigRefusal::Invalid { param, .. } => param.clone(),
                    UserConfigRefusal::Build(_) => None,
                };
                (refusal.status(), None, param, refusal.to_string())
            }
        };
        DispatchError::Rejected {
            status,
            error_type: error_type.unwrap_or_else(|| String::from(openai_error_type_for(status))),
            param,
            code: status.to_string(),
            message,
        }
    }
}

// _handle_llm_api_exception keeps a status_code in 400..=599 and answers 500 otherwise
fn class_answer(class: &ErrorClass) -> Answer {
    let metadata = class.metadata();
    let status = if (400_u16..=599_u16).contains(&metadata.status_code) {
        metadata.status_code
    } else {
        INTERNAL_STATUS
    };
    (
        status,
        wire_text(metadata.error_type),
        wire_text(metadata.param),
        class_message(class),
    )
}

fn wire_text(field: WireField) -> Option<String> {
    match field {
        WireField::Text(text) if text != "None" => Some(text),
        WireField::Text(_) | WireField::Null | WireField::Missing(_) => None,
    }
}
