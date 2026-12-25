use betterlite_core::api::file_content_stream::ContentAnswer;
use betterlite_models::model_registration::JsonObject;

use super::super::ports::{BufferedReply, OpenedContent, StreamHidden, StreamedReply};
use super::text;

pub(super) fn opened(data: &JsonObject, answer: ContentAnswer) -> OpenedContent {
    match answer {
        ContentAnswer::Buffered(content) => OpenedContent::Buffered(
            Some(BufferedReply {
                status: content.status,
                headers: content.headers,
                body: content.body,
            }),
            String::new(),
        ),
        ContentAnswer::Streamed(streamed) => OpenedContent::Streamed(Box::new(StreamedReply {
            headers: streamed.headers,
            response: streamed.response,
            hidden: StreamHidden {
                model_id: String::new(),
                cache_key: String::new(),
                api_base: text(data, "api_base").map_or_else(String::new, str::to_owned),
            },
        })),
    }
}
