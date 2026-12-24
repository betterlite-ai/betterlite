use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::openai_base_config::Object;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerRouteType {
    UploadFile,
    ListFiles,
    RetrieveFile,
    DeleteFile,
    RetrieveFileContent,
    Create,
    List,
    Retrieve,
    Delete,
}

impl ContainerRouteType {
    pub const ALL: [Self; 9] = [
        Self::UploadFile,
        Self::ListFiles,
        Self::RetrieveFile,
        Self::DeleteFile,
        Self::RetrieveFileContent,
        Self::Create,
        Self::List,
        Self::Retrieve,
        Self::Delete,
    ];

    // the route_type the proxy hands route_request, which is also the Router method's name
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::UploadFile => "aupload_container_file",
            Self::ListFiles => "alist_container_files",
            Self::RetrieveFile => "aretrieve_container_file",
            Self::DeleteFile => "adelete_container_file",
            Self::RetrieveFileContent => "aretrieve_container_file_content",
            Self::Create => "acreate_container",
            Self::List => "alist_containers",
            Self::Retrieve => "aretrieve_container",
            Self::Delete => "adelete_container",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "aupload_container_file" => Some(Self::UploadFile),
            "alist_container_files" => Some(Self::ListFiles),
            "aretrieve_container_file" => Some(Self::RetrieveFile),
            "adelete_container_file" => Some(Self::DeleteFile),
            "aretrieve_container_file_content" => Some(Self::RetrieveFileContent),
            "acreate_container" => Some(Self::Create),
            "alist_containers" => Some(Self::List),
            "aretrieve_container" => Some(Self::Retrieve),
            "adelete_container" => Some(Self::Delete),
            _ => None,
        }
    }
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
}

#[async_trait]
pub trait ContainerCalls: Send + Sync {
    async fn call(
        &self,
        route: ContainerRouteType,
        args: ContainerCallArgs,
    ) -> Result<ContainerReply, ContainerCallError>;
}
