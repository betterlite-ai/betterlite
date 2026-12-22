use betterlite_http::interactions::base::UpstreamResponse;
use betterlite_interactions::types::json::{Json as ApiJson, Object};
use betterlite_interactions::types::response::InteractionsApiResponse;
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::studio_interactions::records::InteractionResponse;

use super::error::GoogleInteractionError;

// records change crates through serde text, so every field and numeric spelling travels as the provider sent it
pub(super) fn via_serde<Source, Target>(value: &Source) -> Result<Target, serde_json::Error>
where
    Source: Serialize + ?Sized,
    Target: DeserializeOwned,
{
    let mut encoded: Vec<u8> = Vec::new();
    serde_json::to_writer(&mut encoded, value)?;
    serde_json::from_slice(&encoded)
}

pub(super) fn reply_headers(response: &UpstreamResponse) -> IndexMap<String, String> {
    let mut headers = IndexMap::with_capacity(response.headers.len());
    for (name, value) in &response.headers {
        headers.insert(name.clone(), value.clone());
    }
    headers
}

pub(super) fn interaction_response(
    decoded: &InteractionResponse,
) -> Result<InteractionsApiResponse, GoogleInteractionError> {
    let mut response: InteractionsApiResponse =
        via_serde(&decoded.record).map_err(GoogleInteractionError::Record)?;
    let headers: Object =
        via_serde(&decoded.hidden_params.headers).map_err(GoogleInteractionError::Record)?;
    response
        .hidden_params
        .insert("headers".to_owned(), ApiJson::Object(headers));
    if let Some(additional) = &decoded.hidden_params.additional_headers {
        let projected: Object = via_serde(additional).map_err(GoogleInteractionError::Record)?;
        response
            .hidden_params
            .insert("additional_headers".to_owned(), ApiJson::Object(projected));
    }
    Ok(response)
}
