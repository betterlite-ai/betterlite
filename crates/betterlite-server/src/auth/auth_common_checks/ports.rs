use betterlite_auth::auth_common_checks::context::{RequestMetadataPort, TraceIdPort};
use betterlite_auth::central_auth_checks::input::PreAuthMetadata;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::tags_from_request_body;
use betterlite_core::api::request_metadata_safety::identity::get_chain_id_from_headers;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_core::api::request_principal_metadata::tags::{
    apply_header_tags, apply_key_tags, pre_seed_litellm_metadata,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use indexmap::IndexMap;

// B1106's metadata pre-seed, key tag merge and tag read over the request body the auth chain parsed
pub(crate) struct CoreMetadata;

impl RequestMetadataPort for CoreMetadata {
    fn pre_seed_metadata(&self, body: &mut JsonObject, route: &str) {
        let mut data = request_data(body);
        pre_seed_litellm_metadata(&mut data, route);
        *body = data.into_iter().collect();
    }

    fn apply_key_tags(&self, body: &mut JsonObject, key_metadata: &Payload) {
        let mut data = request_data(body);
        apply_key_tags(&mut data, &metadata_of(key_metadata), ApiLimits::default());
        *body = data.into_iter().collect();
    }

    fn tags(&self, body: &JsonObject) -> Vec<String> {
        tags_from_request_body(&request_data(body))
    }
}

// the pre-auth metadata pass: the litellm_metadata pre-seed and the client header tags, before common_checks reads the body
impl PreAuthMetadata for CoreMetadata {
    fn pre_seed(&self, body: &mut JsonObject, route: &str) {
        let mut data = request_data(body);
        pre_seed_litellm_metadata(&mut data, route);
        *body = data.into_iter().collect();
    }

    fn apply_header_tags(&self, body: &mut JsonObject, headers: &HeaderMap) {
        let mut data = request_data(body);
        apply_header_tags(&mut data, &header_index(headers), ApiLimits::default());
        *body = data.into_iter().collect();
    }
}

// the header name/value pairs apply_header_tags joins into the client's tag list
fn header_index(headers: &HeaderMap) -> IndexMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

// the key tags B1106 merges: the only metadata entry apply_key_tags reads
fn metadata_of(payload: &Payload) -> Metadata {
    let mut metadata = Metadata::new();
    if let Some(tags) = payload.0.get("tags") {
        metadata.insert("tags".to_owned(), json_of(tags.clone()));
    }
    metadata
}

// the body the auth stages carry is a sorted map; the core metadata slice keeps insertion order
fn request_data(body: &JsonObject) -> RequestData {
    body.iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn json_of(data: JsonData) -> Json {
    match data {
        JsonData::Null => Json::Null,
        JsonData::Bool(value) => Json::Bool(value),
        JsonData::Number(value) => Json::Number(value),
        JsonData::String(value) => Json::Text(value),
        JsonData::Array(items) => Json::List(items.into_iter().map(json_of).collect()),
        JsonData::Object(fields) => Json::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name, json_of(value)))
                .collect(),
        ),
    }
}

// B1105's trace id read, so an agent key that requires one sees the caller's chain id
pub(crate) struct HeaderTrace;

impl TraceIdPort for HeaderTrace {
    fn chain_id(&self, headers: &IndexMap<String, String>) -> Option<String> {
        get_chain_id_from_headers(headers)
    }
}
