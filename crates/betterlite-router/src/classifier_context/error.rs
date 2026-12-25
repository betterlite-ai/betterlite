use betterlite_core::api::response_chat_history::error::HistoryError;
use betterlite_core::api::response_chat_request::error::RequestError;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use thiserror::Error;

use crate::classifier_message_text::error::ClassifierTextError;

#[derive(Debug, Error)]
pub enum ClassifierContextError {
    #[error(transparent)]
    Text(#[from] ClassifierTextError),
    #[error(transparent)]
    History(#[from] HistoryError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Request(#[from] RequestError),
}
