use axum::Json as AxumJson;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::route_match::canonical::{RequestRouteSource, ScopeFields};
use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use http::request::Parts;

use super::processing::VectorFileReply;
use crate::api::vector_file_resolution::RequestFacts;

// The request pieces B1075 reads; these routes are GETs, so the body is always empty
pub(super) fn request_facts<'facts>(
    parts: &'facts Parts,
    body: &'facts RequestBody,
) -> RequestFacts<'facts> {
    RequestFacts {
        method: "GET",
        query: parts.uri.query(),
        headers: &parts.headers,
        body,
        route: RequestRouteSource {
            scope: Some(ScopeFields {
                path: Some(parts.uri.path()),
                app_root_path: None,
                root_path: None,
            }),
            url_path: parts.uri.path(),
        },
    }
}

// the handler inserts custom_llm_provider only when the request has none and the provider resolved
pub(super) fn insert_provider(data: &mut JsonObject, provider: Option<ProviderId>) {
    let Some(found) = provider else {
        return;
    };
    if data.contains_key("custom_llm_provider") {
        return;
    }
    data.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(<&'static str>::from(found).to_owned()),
    );
}

// The processor's JSON body with its own headers, then the route's extra headers overwriting by name
pub(super) fn reply_response(reply: VectorFileReply, extra: &HeaderMap) -> Response {
    let mut response = AxumJson(reply.body).into_response();
    insert_headers(response.headers_mut(), &reply.headers);
    insert_headers(response.headers_mut(), extra);
    response
}

fn insert_headers(target: &mut HeaderMap, source: &HeaderMap) {
    for (name, value) in source {
        target.insert(name.clone(), value.clone());
    }
}
