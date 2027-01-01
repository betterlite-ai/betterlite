use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::vector_search_execution::config::Params;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::rag_query_call::pipeline::SearchStepCall;
use betterlite_sdk::rag_query_call::pipeline::native::VectorStoreSearch;
use indexmap::IndexMap;
use serde_json::Number;
use uuid::Uuid;

use crate::api::vector_search_routes::leg::sdk_leg;
use crate::api::vector_search_routes::registry::Stores;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

// aquery's litellm.vector_stores.asearch over the stores and transport the search route uses
pub(super) struct RagSearch {
    pub(super) server: Arc<ServerState>,
    pub(super) stores: Arc<Stores>,
}

#[async_trait]
impl VectorStoreSearch for RagSearch {
    async fn search(
        &self,
        call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, ErrorClass> {
        let mut fields: Params = call.params.fields.clone();
        fields.insert(
            String::from("vector_store_id"),
            Json::Text(call.vector_store_id.to_owned()),
        );
        fields.insert(String::from("query"), Json::Text(call.query.to_owned()));
        if let Some(provider) = call.custom_llm_provider {
            fields.insert(
                String::from("custom_llm_provider"),
                Json::Text(provider.to_owned()),
            );
        }
        if let Some(limit) = call.max_num_results {
            fields.insert(
                String::from("max_num_results"),
                Json::Number(Number::from(limit)),
            );
        }
        let arguments =
            serde_json::to_value(&fields).map_err(|error| plain_error(&error.to_string()))?;
        let redactor = &self.server.executor.redactor;
        let id = Uuid::new_v4().to_string();
        let mut logging = logging_state(redactor, "asearch", "", &id, &IndexMap::new())
            .map_err(|error| plain_error(&error.to_string()))?;
        let server = self.server.as_ref();
        let route = RouteType::VectorStoreSearch;
        let body = sdk_leg(server, &self.stores, route, arguments, &mut logging).await?;
        serde_json::to_value(&body)
            .and_then(serde_json::from_value)
            .map_err(|error| plain_error(&error.to_string()))
    }
}
