use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::container_ownership::ContainerForwardingParams;
use betterlite_prompts::arguments::json::{Json, Object};
use indexmap::IndexMap;

use super::Endpoint;
use crate::api::container_file_requests::{
    ContainerFileRequestError, ContainerProcessingReply, ContainerRequestData, ProviderHints,
    RequestFailure, pick_provider,
};
use crate::api::fine_tuning_reply::unauthenticated;
use crate::api::request_intake::request::query_pairs;
use crate::auth::auth_identity::AuthContext;

pub(super) async fn handle(
    State(endpoint): State<Arc<Endpoint>>,
    Path(path): Path<IndexMap<String, String>>,
    parts: Parts,
) -> Response {
    let Some(caller) = parts.extensions.get::<AuthContext>() else {
        return unauthenticated();
    };
    endpoint
        .process_json_request(&parts, &path, caller)
        .await
        .into_response()
}

impl Endpoint {
    async fn process_json_request(
        &self,
        parts: &Parts,
        path: &IndexMap<String, String>,
        caller: &AuthContext,
    ) -> Result<ContainerProcessingReply, ContainerFileRequestError> {
        let mut fields = query_data(parts, &self.query_names);
        for (name, value) in path {
            fields.insert(name.clone(), Json::Text(value.clone()));
        }
        let provider = pick_provider(&ProviderHints::from_request(parts));
        if let Some(id) = path.get("container_id") {
            let access = &self.requests.access;
            let identity = access.check_access(id, caller, &provider).await?;
            let forwarding = access
                .forwarding_params(
                    id,
                    &identity.original_container_id,
                    &identity.custom_llm_provider,
                )
                .await?;
            update(&mut fields, forwarding);
        } else {
            fields.insert("custom_llm_provider".to_owned(), Json::Text(provider));
        }
        let data = ContainerRequestData::Json(fields);
        let processing = &self.requests.processing;
        match processing
            .process(parts, &data, &self.route_type, caller)
            .await
        {
            Ok(reply) => Ok(reply),
            Err(error) => {
                let failure = RequestFailure::from(error);
                let mapped = processing
                    .handle_exception(parts, failure, caller, &data)
                    .await;
                Err(ContainerFileRequestError::Processing(Box::new(mapped)))
            }
        }
    }
}

fn query_data(parts: &Parts, declared: &[String]) -> Object {
    let query: Object = query_pairs(&parts.uri)
        .into_iter()
        .map(|(key, value)| (key, Json::Text(value)))
        .collect();
    let mut fields = Object::new();
    for name in declared {
        if let Some(value) = query.get(name) {
            fields.insert(name.clone(), value.clone());
        }
    }
    fields.shift_insert(0, "query_params".to_owned(), Json::Object(query));
    fields
}

fn update(fields: &mut Object, forwarding: ContainerForwardingParams) {
    fields.insert(
        "container_id".to_owned(),
        Json::Text(forwarding.container_id),
    );
    fields.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(forwarding.custom_llm_provider),
    );
    if let Some(model) = forwarding.model_id {
        fields.insert("model_id".to_owned(), Json::Text(model));
    }
}
