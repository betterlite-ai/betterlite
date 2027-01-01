pub(crate) mod dispatch;
mod failure;
mod routing;
mod tests;

use std::mem::take;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, State};
use axum::http::{HeaderMap, header::CONTENT_TYPE, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_ocr::ocr_input::OcrDocumentInput;
use betterlite_ocr::request_format::{
    OCR_REQUEST_FORMAT_HEADER, OCR_REQUEST_FORMAT_PARAM, RequestFormat,
};
use betterlite_openai::openai_base_config::Object;

use self::failure::{RouteError, failed};
use self::routing::Routed;
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::ocr_request::{
    OcrDocument, ParsedForm, ParsedOcrRequest, RawOcrRequest, native_response, parse_ocr_request,
};
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::{CallFailure, RouteHooks, header_texts, overlay};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
pub(crate) struct Pipeline {
    pub(crate) server: Arc<ServerState>,
    pub(crate) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

pub(crate) fn mount(pipeline: Pipeline) -> Router {
    Router::new()
        .route("/v1/ocr", post(handle))
        .route("/ocr", post(handle))
        .layer(DefaultBodyLimit::disable())
        .with_state(pipeline)
}

struct Call<'request> {
    server: &'request Arc<ServerState>,
    parts: &'request Parts,
    key: &'request UserAPIKeyAuth,
    data: Object,
    id: Option<String>,
}

async fn handle(
    State(pipeline): State<Pipeline>,
    Extension(key): Extension<UserAPIKeyAuth>,
    parts: Parts,
    body: Bytes,
) -> Response {
    let mut call = Call {
        server: &pipeline.server,
        parts: &parts,
        key: &key,
        data: Object::new(),
        id: None,
    };
    match Box::pin(call.process(pipeline.step.as_ref(), &body)).await {
        Ok(response) => response,
        Err(error) => Box::pin(failed(call, error)).await,
    }
}

impl Call<'_> {
    async fn process(
        &mut self,
        step: &dyn PreCall<UserAPIKeyAuth>,
        body: &[u8],
    ) -> Result<Response, LlmApiFailure> {
        let parsed = parse_ocr_request(&raw_request(self.parts, body)).map_err(RouteError::from)?;
        let format = parsed.req_format;
        let upload = self.unpack(parsed)?;
        let client_model = self
            .parts
            .extensions
            .get::<Markers>()
            .and_then(|markers| markers.client_model.as_deref())
            .or_else(|| self.data.get("model")?.as_str())
            .map(str::to_owned);
        let prepared = self.prepare(step).await?;
        let hooks = RouteHooks::for_key(
            self.server,
            self.key.clone(),
            &self.parts.headers,
            CallType::Aocr,
        );
        let (id, hooked) = hooks.attach(prepared);
        self.id = Some(id.clone());
        self.data = hooked.data;
        let routed = routing::route(
            self.server,
            self.key,
            self.data.clone(),
            upload,
            &hooked.logging,
        );
        let response = Box::pin(hooked.hooks.during(&mut self.data, &id, routed))
            .await
            .map_err(|error| match error {
                CallFailure::Hook(hook) => LlmApiFailure::from(hook),
                CallFailure::Call(failure) => failure,
            })?;
        self.answer(&hooked.hooks, response, format, client_model.as_deref())
            .await
    }

    async fn prepare(
        &mut self,
        step: &dyn PreCall<UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, LlmApiFailure> {
        let input = PreCallInput {
            data: take(&mut self.data),
            request: self.parts,
            key: self.key,
            route_type: RouteType::Ocr,
            version: Some(VERSION),
            model: None,
            skip_guardrails: false,
        };
        let mut prepared = step.pre_call(input).await.map_err(|error| {
            self.data = error.data;
            self.id = self
                .data
                .get("litellm_call_id")
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            LlmApiFailure::from(error.failure)
        })?;
        // Post-call guardrails use this projection when the route has no response kind.
        let mut projection = Object::new();
        projection.insert(
            "call_type".to_owned(),
            JsonValue::String(prepared.logging.call_type.clone()),
        );
        projection.insert(
            "litellm_call_id".to_owned(),
            JsonValue::String(prepared.logging.litellm_call_id.clone()),
        );
        prepared.data.insert(
            "litellm_logging_obj".to_owned(),
            JsonValue::Object(projection),
        );
        Ok(prepared)
    }

    fn unpack(&mut self, parsed: ParsedOcrRequest) -> Result<Option<OcrDocumentInput>, RouteError> {
        self.data = serde_json::from_value(serde_json::to_value(parsed.fields)?)?;
        // the route never takes a caller's credentials, so the router alone chooses them
        self.data.remove("api_key");
        self.data.remove("api_base");
        if let Some(format) = parsed.req_format {
            let value = match format {
                RequestFormat::Native => "native",
                RequestFormat::Litellm => "litellm",
            };
            self.data
                .insert(OCR_REQUEST_FORMAT_PARAM.to_owned(), JsonValue::from(value));
        }
        let upload = match parsed.document {
            Some(OcrDocument::Inline(fields)) => {
                self.data
                    .insert("document".to_owned(), serde_json::to_value(fields)?);
                None
            }
            Some(OcrDocument::Upload {
                bytes,
                filename,
                mime_type,
            }) => {
                let mut document = Object::new();
                document.insert("type".to_owned(), JsonValue::from("file"));
                self.data
                    .insert("document".to_owned(), JsonValue::Object(document));
                Some(OcrDocumentInput::Bytes {
                    bytes,
                    file_name: filename,
                    mime_type,
                })
            }
            None => None,
        };
        Ok(upload)
    }

    async fn answer(
        &mut self,
        hooks: &RouteHooks,
        routed: Routed,
        format: Option<RequestFormat>,
        client_model: Option<&str>,
    ) -> Result<Response, LlmApiFailure> {
        let Routed { response, hidden } = routed;
        let body = serde_json::to_value(&response).map_err(RouteError::from)?;
        let mut headers = HeaderMap::new();
        let mut answered = hooks.answer(&mut self.data, body, &mut headers).await?;
        let view = KeyHeaderView::from_key(self.key).map_err(RouteError::from)?;
        let cost = header_cost(&hidden, &self.data);
        let mut input = header_input(view, self.id.as_deref(), &hidden, &self.data, cost);
        input.version = Some(VERSION.to_owned());
        let mut custom = custom_headers(&input, self.server.config.sections.detailed_timing);
        custom.extend(headers);
        if let Some(native) = native_response::select(
            format,
            response.provider_native_response.as_ref(),
            &header_texts(&custom).into_iter().collect::<Vec<_>>(),
        ) {
            let mut result = Json(native.payload).into_response();
            overlay(result.headers_mut(), native.headers.into_iter().collect());
            return Ok(result);
        }
        if let JsonValue::Object(fields) = &mut answered {
            override_model(fields, &hidden, &self.data, client_model);
            finish_body(fields, &self.data);
        }
        Ok((custom, Json(answered)).into_response())
    }
}

fn raw_request(parts: &Parts, body: &[u8]) -> RawOcrRequest {
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let (content_type, cached_form) = if body.is_empty() {
        (None, parts.extensions.get::<ParsedForm>().cloned())
    } else {
        (header(CONTENT_TYPE.as_str()), None)
    };
    RawOcrRequest {
        content_type,
        body: body.to_vec(),
        header_req_format: header(OCR_REQUEST_FORMAT_HEADER),
        cached_form,
    }
}
