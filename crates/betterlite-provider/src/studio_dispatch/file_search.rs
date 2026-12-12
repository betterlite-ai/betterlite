use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::studio_identity::Settings;
use betterlite_core::api::vector_search_execution::config::{
    Params, PreparedSearch, SearchConfig, SearchQuery, SearchRequest, VectorStoreLogging,
    VectorStoreResponse,
};
use betterlite_core::api::vector_search_execution::error::{DirectFailure, SearchError};
use betterlite_core::api::vector_store_http_create_read::config::CreateReadConfig;
use betterlite_core::api::vector_store_http_create_read::error::CapabilityError;
use betterlite_core::api::vector_store_http_write::config::{WriteConfig, WriteParams};
use betterlite_core::api::vector_store_http_write::error::{
    BaseLlmException, HeaderMap, UrlFailure, header_map,
};
use betterlite_core::api::vector_store_http_write::service::{WriteRequest, WriteTransport};
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_openai::vector_stores::Headers;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::studio_file_search::RequestParams;
use betterlite_vertex::studio_file_search::config::validate_environment;
use betterlite_vertex::studio_file_search::create::create_request;
use betterlite_vertex::studio_file_search::decode::{
    Decoded, RawResponse, Shape, decode_studio_file_search,
};
use betterlite_vertex::studio_file_search::request::{
    SearchInput, SearchQuery as StudioQuery, search_request,
};
use betterlite_vertex::studio_identity::API_VERSION;
use http::Response;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

mod tests;

#[derive(Clone)]
pub struct FileSearch {
    pub settings: Settings,
    pub local: LocalTimeContext,
}

#[derive(Deserialize)]
struct Options {
    api_key: Option<SecretString>,
    model: Option<String>,
    api_base: Option<String>,
    max_num_results: Option<i64>,
}

fn options(fields: &Params) -> Result<Options, SearchError> {
    let values: Options = serde_json::to_value(fields)
        .and_then(serde_json::from_value)
        .map_err(SearchError::Encode)?;
    if let Some(model) = &values.model {
        let name = model.strip_prefix("gemini/").unwrap_or(model);
        if name.contains(['/', '?', '#', '\\']) {
            return Err(SearchError::Field {
                field: "model",
                expected: "a Gemini model name",
            });
        }
    }
    Ok(values)
}

impl FileSearch {
    fn headers(
        &self,
        headers: Headers,
        api_key: Option<SecretString>,
        model: Option<String>,
    ) -> Headers {
        let caller: BTreeMap<String, String> = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect();
        let credentials = RequestParams { api_key, model };
        validate_environment(&caller, Some(&credentials), &self.settings)
    }
}

impl SearchConfig for FileSearch {
    fn validate_environment(
        &self,
        headers: Headers,
        litellm_params: &Params,
    ) -> Result<Headers, SearchError> {
        let fields = options(litellm_params)?;
        Ok(self.headers(headers, fields.api_key, fields.model))
    }

    fn complete_url(&self, litellm_params: &Params) -> Result<String, SearchError> {
        let fields = options(litellm_params)?;
        Ok(fields
            .api_base
            .unwrap_or_else(|| self.settings.api_base.clone()))
    }

    fn transform_search_request(
        &self,
        request: SearchRequest<'_>,
    ) -> Result<PreparedSearch, SearchError> {
        let query = match request.query {
            SearchQuery::Text(text) => StudioQuery::Text(text.clone()),
            SearchQuery::Sequence(parts) => StudioQuery::Sequence(parts.clone()),
        };
        let fields = options(request.litellm_params)?;
        let credentials = RequestParams {
            api_key: fields.api_key,
            model: fields.model,
        };
        let plan = search_request(&SearchInput {
            vector_store_id: request.vector_store_id,
            query: &query,
            filters: request.optional_params.get("filters"),
            max_num_results: options(request.optional_params)?.max_num_results,
            extra_body: None,
            params: &credentials,
            api_base: Some(request.api_base),
            settings: &self.settings,
        })
        .map_err(|error| DirectFailure(Box::new(error)))?;
        let details = &mut request.logging.model_call_details;
        details.insert("query".to_owned(), Json::Text(plan.query));
        details.insert(
            "vector_store_id".to_owned(),
            Json::Text(plan.vector_store_id),
        );
        let Json::Object(body) = plan.body else {
            return Err(SearchError::Field {
                field: "body",
                expected: "an object",
            });
        };
        Ok((plan.url, body.into_iter().collect()))
    }

    fn transform_search_response(
        &self,
        response: &VectorStoreResponse,
        logging: &mut VectorStoreLogging,
    ) -> Result<VectorStoreSearchResponse, SearchError> {
        let raw = RawResponse {
            status: response.status_code,
            headers: &response.headers,
            body: &response.body,
        };
        let Some(Json::Text(query)) = logging.model_call_details.get("query") else {
            return Err(SearchError::Field {
                field: "query",
                expected: "a string",
            });
        };
        let decoded = decode_studio_file_search(Shape::Search, &raw, query, &self.local)
            .map_err(|error| DirectFailure(Box::new(error)))?;
        match decoded {
            Decoded::Search(result) => Ok(*result),
            Decoded::Create(_) => Err(SearchError::Field {
                field: "response",
                expected: "a search result",
            }),
        }
    }

    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        BaseLlmException {
            status_code,
            message: message.to_owned(),
            headers,
            status_code_is_synthesized: false,
        }
    }
}

impl CreateReadConfig for FileSearch {
    fn validate_create(&self) -> Result<(), CapabilityError> {
        Ok(())
    }
    fn provider(&self) -> &dyn WriteConfig {
        self
    }
}

impl WriteConfig for FileSearch {
    fn validate_environment(&self, headers: Headers, params: &WriteParams) -> Headers {
        self.headers(headers, params.api_key.clone(), None)
    }
    fn complete_url(&self, params: &WriteParams) -> Result<String, UrlFailure> {
        let base = params.api_base.as_ref().unwrap_or(&self.settings.api_base);
        Ok(create_request(None, &format!("{base}/{API_VERSION}")).url)
    }
    fn transform_create_response(
        &self,
        response: &Response<Vec<u8>>,
    ) -> Result<Json, BaseLlmException> {
        let raw = RawResponse {
            status: response.status().as_u16(),
            headers: &BTreeMap::new(),
            body: response.body(),
        };
        let failure = || {
            SearchConfig::error_class(
                self,
                "invalid file search store",
                502,
                header_map(response.headers()),
            )
        };
        let decoded = decode_studio_file_search(Shape::Create, &raw, "", &self.local)
            .map_err(|_error| failure())?;
        match decoded {
            Decoded::Create(store) => serde_json::to_value(store)
                .and_then(serde_json::from_value)
                .map_err(|_error| failure()),
            Decoded::Search(_) => Err(failure()),
        }
    }
    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        SearchConfig::error_class(self, message, status_code, headers)
    }
}

// B2485 always builds the OpenAI create body, so the Studio transport substitutes B1390's payload before sending.
#[derive(Clone)]
pub struct Transport {
    pub client: ProxiedClient,
    pub studio_create: Option<Vec<u8>>,
}

impl WriteTransport for Transport {
    fn default_timeout(&self) -> Duration {
        self.client.default_timeout()
    }
    async fn send(&self, mut request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        if let Some(payload) = &self.studio_create {
            request.body = RequestBody::Json(payload.clone());
        }
        WriteTransport::send(&self.client, request).await
    }
}
