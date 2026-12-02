use std::mem;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::{
    FileMetadata, ListedResponse, ProviderHints, ProviderSelection, built_page, select_provider,
};
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;
use serde::Serialize;

use super::errors;
use super::ports::{FileReadFailure, FileReadState, FileReply, Operation, ReadCall, ReadKey};
use super::request;
use super::request::Query;
use crate::api::fine_tuning_reply;
use crate::api::provider_hints::{provider_from_body, provider_from_headers, provider_from_query};
use crate::api::request_payload::{RequestJson, request_json};
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallInput, PreCallOutput};

const CALL_ID: &str = "litellm_call_id";

pub(super) enum Failure {
    Response(Box<Response>),
    Refused(FileReadFailure),
}

pub(super) struct Start<'flow, Catalog, Grants> {
    pub(super) state: &'flow FileReadState<Catalog, Grants>,
    pub(super) principal: &'flow Principal,
    pub(super) auth: &'flow UserAPIKeyAuth,
    pub(super) key: ReadKey,
    pub(super) parts: &'flow Parts,
    pub(super) body: Body,
}

pub(super) struct Flow<'flow, Catalog, Grants> {
    pub(super) state: &'flow FileReadState<Catalog, Grants>,
    pub(super) principal: &'flow Principal,
    pub(super) auth: &'flow UserAPIKeyAuth,
    pub(super) key: ReadKey,
    pub(super) parts: &'flow Parts,
    pub(super) operation: Operation,
    pub(super) data: JsonMap,
    // the parsed request body; LiteLLM reads it for the provider hint but never merges it into data
    pub(super) body_data: JsonMap,
    pub(super) hidden: JsonMap,
    pub(super) body: Body,
}

impl<'flow, Catalog, Grants> Flow<'flow, Catalog, Grants> {
    pub(super) fn new(
        start: Start<'flow, Catalog, Grants>,
        operation: Operation,
        data: JsonMap,
    ) -> Self {
        Self {
            state: start.state,
            principal: start.principal,
            auth: start.auth,
            key: start.key,
            parts: start.parts,
            operation,
            data,
            body_data: JsonMap::new(),
            hidden: JsonMap::new(),
            body: start.body,
        }
    }

    pub(super) async fn pre_call(&mut self, route_type: RouteType) -> Result<(), Failure> {
        let input = PreCallInput {
            data: mem::take(&mut self.data),
            request: self.parts,
            key: &self.key,
            route_type,
            version: Some(self.state.version.as_str()),
            model: None,
            skip_guardrails: false,
        };
        match self.state.pre_call.pre_call(input).await {
            Ok(PreCallOutput { data, .. }) => {
                self.data = data;
                Ok(())
            }
            Err(error) => {
                self.data = error.data;
                Err(Failure::Refused(refused_pre_call(error.failure)))
            }
        }
    }

    pub(super) async fn validate_managed(&self, file_id: &str) -> Result<(), Failure> {
        validate_managed_id(
            self.state.require_managed_files,
            Some(file_id),
            ResourceKind::File,
            self.state.managed_files.as_deref(),
            self.principal,
        )
        .await
        .map_err(|error| Failure::Refused(errors::managed(error)))
    }

    pub(super) async fn absorb(&mut self) -> Result<(), Failure> {
        let limit = self.state.limits.max_json_bytes;
        let bytes =
            read_body(mem::take(&mut self.body), limit)
                .await
                .map_err(|error| match error {
                    BufferError::TooLarge { observed } => {
                        Failure::Response(Box::new(body_too_large_response(observed, limit)))
                    }
                    BufferError::Unreadable(_reason) => {
                        Failure::Response(Box::new(unreadable_body_response()))
                    }
                })?;
        let parsed = request_json(
            self.parts,
            &bytes,
            &self.state.request_body,
            &self.state.limits,
        )
        .map_err(Failure::Response)?;
        if let RequestJson::Object(object) = parsed {
            self.body_data = object;
        }
        Ok(())
    }

    pub(super) fn provider(
        &self,
        provider_path: Option<&str>,
        query: &Query,
        fallback: Option<&str>,
    ) -> Result<Option<String>, Failure> {
        let query_provider = provider_from_query(self.parts.uri.query());
        let header = provider_from_headers(&self.parts.headers);
        let hints = ProviderHints {
            path: provider_path.or(query.provider.as_deref()),
            header: header.as_deref(),
            query: query_provider.as_deref(),
            body: provider_from_body(&self.body_data),
        };
        match select_provider(hints, fallback) {
            ProviderSelection::Named(name) => Ok(Some(name)),
            ProviderSelection::Missing => Ok(None),
            ProviderSelection::NotText(value) => {
                let rendered = serde_json::to_string(&value).unwrap_or_default();
                Err(Failure::Refused(FileReadFailure::Raised(format!(
                    "{rendered} is not a valid LlmProviders"
                ))))
            }
        }
    }

    pub(super) fn finish<Payload: Serialize>(&self, body: &Payload) -> Result<Response, Failure> {
        let encoded = serde_json::to_vec(body)
            .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
        let mut response = Response::new(Body::from(encoded));
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let headers = fine_tuning_reply::success_headers(
            self.state.version.as_str(),
            self.state.detailed_timing,
            self.auth,
            &self.hidden,
        )
        .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
        response.headers_mut().extend(headers);
        let call_id = self
            .data
            .get(CALL_ID)
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        self.state.hooks.success_status(call_id);
        Ok(response)
    }
}

pub(super) fn refused_pre_call(failure: PreCallFailure) -> FileReadFailure {
    match failure {
        PreCallFailure::Proxy(exception) => FileReadFailure::Proxy(exception),
        PreCallFailure::RateLimited(limited) => {
            FileReadFailure::Proxy(Box::new(errors::rate_limited_exception(&limited)))
        }
        PreCallFailure::Http { status, detail } => FileReadFailure::Http {
            status,
            detail: detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned),
        },
    }
}

pub(super) fn credentials_provider(credentials: &JsonObject) -> Result<String, FileReadFailure> {
    match credentials.get("custom_llm_provider") {
        Some(Json::Text(name)) => Ok(name.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => Err(FileReadFailure::Raised(String::from(
            "'custom_llm_provider'",
        ))),
    }
}

pub(super) async fn read<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    operation: Operation,
    file_id: String,
    purpose: Option<String>,
    provider: &str,
    trusted: Option<TrustedCredentials>,
) -> Result<Option<FileReply>, FileReadFailure> {
    let call = ReadCall {
        operation,
        file_id,
        purpose,
        kwargs: request::read_kwargs(&flow.data, provider),
        trusted,
    };
    flow.state.sdk.read(&call).await
}

pub(super) fn listed_response(answer: &ReadAnswer) -> ListedResponse {
    match answer {
        ReadAnswer::File(file) => ListedResponse::File(FileMetadata::from(file.as_ref())),
        ReadAnswer::Listing(FileListing::Files(files)) => {
            ListedResponse::Built(built_page(files.clone()))
        }
        ReadAnswer::Listing(FileListing::Page(page)) => {
            ListedResponse::Passed(page.as_ref().clone())
        }
    }
}

pub(super) fn routed_debug(operation: Operation, model: &str, original_file_id: Option<&str>) {
    match operation {
        Operation::Retrieve => match original_file_id.filter(|original| !original.is_empty()) {
            Some(original) => {
                tracing::debug!(
                    "Retrieved file using model: {}, original_id: {}",
                    model,
                    original
                );
            }
            None => tracing::debug!("Retrieved file using model: {}", model),
        },
        Operation::List => tracing::debug!("Listed files using model: {}", model),
    }
}

pub(super) async fn fail<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    error: FileReadFailure,
) -> Response {
    flow.state.hooks.failure(&flow.data, &error).await;
    let message = match &error {
        FileReadFailure::Status(status) => status.message.clone(),
        FileReadFailure::Http { detail, .. } => detail.clone(),
        FileReadFailure::Proxy(exception) => exception.message.clone(),
        FileReadFailure::Raised(text) => text.clone(),
    };
    tracing::error!(
        "litellm.proxy.proxy_server.{}(): Exception occ{}ured - {}",
        flow.operation.function(),
        "",
        message
    );
    tracing::debug!("{:?}", error);
    fine_tuning_reply::exception_response(&errors::exception(&error, flow.operation))
}

pub(super) async fn refuse<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    failure: Failure,
) -> Response {
    match failure {
        Failure::Response(response) => *response,
        Failure::Refused(error) => fail(flow, error).await,
    }
}
