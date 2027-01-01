use betterlite_models::decisions::Json;
use betterlite_router::classifier_message_text::encrypted::encrypted_classifier_task;
use betterlite_router::classifier_message_text::error::ClassifierTextError;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use indexmap::IndexMap;

use super::service::invalid;
use crate::router_probes::error::OperationError;

// the delegated task B384 extracts from the request's input, which makes the classifier call a Responses one
pub(crate) fn encrypted_task(
    request_kwargs: Option<&RequestKwargs>,
) -> Result<Option<Json>, OperationError> {
    let input = request_kwargs.and_then(|kwargs| kwargs.get("input"));
    let has_messages = request_kwargs.is_some_and(|kwargs| kwargs.contains_key("messages"));
    // the item's input_text parts as the user message the human-ask scan reads
    let resolve_item = |item: &Json| -> Result<Vec<Json>, ClassifierTextError> {
        let Json::Object(fields) = item else {
            return Ok(Vec::new());
        };
        let Some(Json::List(parts)) = fields.get("content") else {
            return Ok(Vec::new());
        };
        let mut converted: Vec<Json> = Vec::new();
        for part in parts {
            let Json::Object(part_fields) = part else {
                continue;
            };
            if !matches!(part_fields.get("type"), Some(Json::Text(kind)) if kind == "input_text") {
                continue;
            }
            let Some(Json::Text(text)) = part_fields.get("text") else {
                continue;
            };
            let mut text_part = IndexMap::new();
            text_part.insert("type".to_owned(), Json::Text("text".to_owned()));
            text_part.insert("text".to_owned(), Json::Text(text.clone()));
            converted.push(Json::Object(text_part));
        }
        if converted.is_empty() {
            return Ok(Vec::new());
        }
        let mut message = IndexMap::new();
        message.insert("role".to_owned(), Json::Text("user".to_owned()));
        message.insert("content".to_owned(), Json::List(converted));
        Ok(vec![Json::Object(message)])
    };
    encrypted_classifier_task::<ClassifierTextError, _>(input, has_messages, resolve_item, &[])
        .map_err(|error| invalid(&error))
}
