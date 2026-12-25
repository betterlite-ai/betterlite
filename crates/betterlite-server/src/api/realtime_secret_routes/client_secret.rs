use betterlite_core::api::realtime_contracts::records::{
    RealtimeClientSecretRequest, RealtimeExpiresAfter,
};
use betterlite_core::api::realtime_ephemeral_ids::prepare::PreparedSession;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;

use super::hooks::JsonObject;

// The client-secrets handler's data: the routing model, the prepared session, and the expiry without its Nones
pub(crate) fn data(
    request: &RealtimeClientSecretRequest,
    prepared: &PreparedSession,
) -> JsonObject {
    let mut data = IndexMap::new();
    data.insert(String::from("model"), Json::Text(prepared.model.clone()));
    match &prepared.session {
        Some(session) => {
            data.insert(String::from("session"), Json::Object(session.clone()));
        }
        None => {
            // only a root model with no session becomes one: {type: realtime, model: <resolved>}
            if request
                .model
                .as_deref()
                .is_some_and(|model| !model.is_empty())
            {
                let session = IndexMap::from([
                    (String::from("type"), Json::Text(String::from("realtime"))),
                    (String::from("model"), Json::Text(prepared.model.clone())),
                ]);
                data.insert(String::from("session"), Json::Object(session));
            }
        }
    }
    if let Some(expiry) = &request.expires_after {
        data.insert(String::from("expires_after"), expiry_json(expiry));
    }
    data
}

// RealtimeExpiresAfter.model_dump(exclude_none=True)
fn expiry_json(expiry: &RealtimeExpiresAfter) -> Json {
    let mut fields = IndexMap::new();
    if let Some(anchor) = &expiry.anchor {
        fields.insert(String::from("anchor"), Json::Text(anchor.clone()));
    }
    if let Some(seconds) = expiry.seconds {
        fields.insert(String::from("seconds"), Json::Number(Number::from(seconds)));
    }
    Json::Object(fields)
}
