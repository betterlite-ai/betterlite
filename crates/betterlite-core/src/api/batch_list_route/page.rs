use betterlite_openai::batches::records::{BatchObject, BatchPage};
use betterlite_openai::xai_batches::transformation::{BatchListObject, OpenAiBatchListResponse};
use serde::Serialize;

use crate::api::file_routing_ids::batch::encode_batch_response_ids;
use crate::api::request_body::JsonObject;

// absent and explicit null stay apart: None omits the key, Some(None) writes null
pub type NullableText = Option<Option<String>>;

#[derive(Debug, thiserror::Error)]
pub enum BatchListPageError {
    #[error("the provider batch list item could not be read as a batch")]
    Item {
        #[source]
        source: serde_json::Error,
    },
}

// The response body list_batches returns: the batch items beside the page fields the provider answered with.
// An OpenAI page emits only the page fields it was given; an xAI page and a router merge emit their fixed set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchListRouteResult {
    pub data: Vec<BatchObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<BatchListObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_id: NullableText,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_id: NullableText,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_page_token: NullableText,
    #[serde(flatten)]
    pub extra: JsonObject,
}

fn extra_text(extra: &JsonObject, field: &str) -> Option<String> {
    extra
        .get(field)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

impl BatchListRouteResult {
    // The SDK cursor page: its items were kept as the raw JSON the provider sent.
    pub fn from_openai_page(page: BatchPage) -> Result<Self, BatchListPageError> {
        let mut data = Vec::with_capacity(page.data.len());
        for item in page.data {
            let decoded = serde_json::from_value::<BatchObject>(item)
                .map_err(|source| BatchListPageError::Item { source })?;
            data.push(decoded);
        }
        Ok(Self {
            data,
            object: None,
            first_id: None,
            last_id: None,
            has_more: page.has_more,
            next_page_token: None,
            extra: page.provider_fields.into_iter().collect(),
        })
    }

    // XAIBatchesHandler.list_batches answers its own OpenAI-shaped list with every field declared.
    #[must_use]
    pub fn from_xai_page(page: OpenAiBatchListResponse) -> Self {
        Self {
            data: page.data,
            object: Some(page.object),
            first_id: Some(page.first_id),
            last_id: Some(page.last_id),
            has_more: Some(page.has_more),
            next_page_token: Some(page.next_page_token),
            extra: JsonObject::new(),
        }
    }

    // encode_batch_response_ids wrapped around every item of the model branch's page.
    #[must_use]
    pub fn encode_for_model(mut self, model: &str) -> Self {
        for batch in &mut self.data {
            encode_batch_response_ids(batch, model);
        }
        self
    }

    fn first_id_value(&self) -> Option<String> {
        match &self.first_id {
            Some(value) => value.clone(),
            None => extra_text(&self.extra, "first_id"),
        }
    }

    fn last_id_value(&self) -> Option<String> {
        match &self.last_id {
            Some(value) => value.clone(),
            None => extra_text(&self.extra, "last_id"),
        }
    }

    // Router.alist_batches: first_id filled once, last_id overwritten by every answered page, has_more any true.
    #[must_use]
    pub fn merged(pages: Vec<Self>) -> Self {
        let mut data = Vec::new();
        let mut first_id = None;
        let mut last_id = None;
        let mut has_more = false;
        for page in pages {
            if first_id.is_none() {
                first_id = page.first_id_value();
            }
            last_id = page.last_id_value();
            has_more = has_more || page.has_more == Some(true);
            data.extend(page.data);
        }
        Self {
            data,
            object: Some(BatchListObject::List),
            first_id: Some(first_id),
            last_id: Some(last_id),
            has_more: Some(has_more),
            next_page_token: None,
            extra: JsonObject::new(),
        }
    }
}
