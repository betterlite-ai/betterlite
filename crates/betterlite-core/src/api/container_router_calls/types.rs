use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::openai_base_config::Object;
use thiserror::Error;

use crate::api::user_router_ports::UserConfigRefusal;

macro_rules! container_routes {
    ($($route:ident => $name:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ContainerRouteType {
            $($route,)+
        }

        impl ContainerRouteType {
            pub const ALL: [Self; 9] = [$(Self::$route,)+];

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$route => $name,)+
                }
            }

            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$route),)+
                    _ => None,
                }
            }
        }
    };
}

container_routes! {
    UploadFile => "aupload_container_file",
    ListFiles => "alist_container_files",
    RetrieveFile => "aretrieve_container_file",
    DeleteFile => "adelete_container_file",
    RetrieveFileContent => "aretrieve_container_file_content",
    Create => "acreate_container",
    List => "alist_containers",
    Retrieve => "aretrieve_container",
    Delete => "adelete_container",
}

// every keyword the SDK call gets, and the upload, which no JSON map can hold
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerCallArgs {
    pub fields: Object,
    pub file: Option<ContainerFileUpload>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerReply {
    Json(JsonValue),
    Bytes(Vec<u8>),
}

// the router's answer after its fallbacks ran: a mapped exception, or a refusal the router raised itself
#[derive(Debug, Error)]
pub enum ContainerRouterError {
    #[error("{}", class_message(.0))]
    Class(ErrorClass),
    #[error("{message}")]
    Refused { message: String },
}

// exception_type() has already mapped every SDK failure, so its class is what the proxy answers with
#[derive(Debug, Error)]
pub enum ContainerSdkError {
    #[error("{}", class_message(.0))]
    Class(ErrorClass),
    #[error("the {key} argument is not {expected}")]
    Argument { key: String, expected: &'static str },
}

#[derive(Debug, Error)]
pub enum ContainerCallError {
    #[error(transparent)]
    Router(#[from] ContainerRouterError),
    #[error(transparent)]
    Sdk(#[from] ContainerSdkError),
    // litellm/__init__.py exports no function of this name, so LiteLLM's getattr raises AttributeError
    #[error("module 'litellm' has no attribute '{0}'")]
    Unavailable(String),
    #[error(transparent)]
    UserConfig(#[from] UserConfigRefusal),
}

#[async_trait]
pub trait ContainerCalls: Send + Sync {
    async fn call(
        &self,
        route: ContainerRouteType,
        args: ContainerCallArgs,
    ) -> Result<ContainerReply, ContainerCallError>;
}
