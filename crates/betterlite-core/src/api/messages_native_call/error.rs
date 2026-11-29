use betterlite_models::resolution::ResolutionError;
use thiserror::Error;

use super::metadata::MetadataError;
use crate::api::messages_native_execute::error::MessagesExecuteError;
use crate::api::messages_native_transform::error::TransformError;
use crate::api::messages_options::error::MessagesOptionsError;
use crate::responses_bridge::ModelInfoError;

// The exception a native provider call answered with, as the provider raised it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeMessagesFailure {
    pub class: String,
    pub message: String,
    pub status: Option<u16>,
    pub kind: Option<String>,
    pub param: Option<String>,
    pub code: Option<String>,
}

// Every failure the dispatcher raises before a branch hands off
#[derive(Debug, Error)]
pub enum MessagesNativeCallError {
    #[error(transparent)]
    Metadata(#[from] MetadataError),
    // the cache hook's own exception stays unclassified, as every callback exception does
    #[error(transparent)]
    Cache(#[from] MessagesExecuteError),
    #[error(transparent)]
    Options(#[from] MessagesOptionsError),
    // B571 and B572's JSON round trip into their prompt types
    #[error(transparent)]
    Transform(#[from] TransformError),
    #[error(transparent)]
    Resolution(#[from] ResolutionError),
    #[error(transparent)]
    Bridge(#[from] ModelInfoError),
    // a JSON number cannot hold a NaN or an infinity
    #[error("the field {field} must be a finite number")]
    Unrepresentable { field: &'static str },
    // boxed to keep the error under result_large_err's 128-byte limit
    #[error("{}", .0.message)]
    Native(Box<NativeMessagesFailure>),
}
