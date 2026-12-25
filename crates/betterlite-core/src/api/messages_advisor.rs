use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use self::credentials::AdvisorCredentials;
use super::messages_fake_stream::MessagesFakeStream;
use super::messages_native_execute::entry::MessagesEntryResult;
use super::messages_native_execute::error::MessagesExecuteError;

pub mod context;
pub mod credentials;
mod error;
pub mod handler;
pub mod settings;
pub mod sub_call;
mod tests;
pub mod tool;
mod wire;

// The interceptor input projected into the typed values the advisor loop runs on.
pub struct MessagesAdvisorInput {
    pub(crate) advisor_model: String,
    pub(crate) max_uses: i64,
    pub(crate) credentials: AdvisorCredentials,
    pub(crate) tools: Vec<Json>,
    pub(crate) messages: Vec<Json>,
    pub(crate) metadata_base: IndexMap<String, Json>,
    pub(crate) parent_request_id: String,
    pub(crate) forwarded: IndexMap<String, Json>,
    pub(crate) no_extras: IndexMap<String, Json>,
    pub(crate) routed: bool,
}

pub enum MessagesAdvisorResult {
    Response(Json),
    Stream(Json),
}

impl MessagesAdvisorResult {
    pub fn into_entry(self) -> Result<MessagesEntryResult, MessagesExecuteError> {
        match self {
            Self::Response(value) => Ok(MessagesEntryResult::Response(value)),
            Self::Stream(value) => {
                let frames = MessagesFakeStream::new(&value)?;
                Ok(MessagesEntryResult::Stream(Box::new(frames)))
            }
        }
    }
}
