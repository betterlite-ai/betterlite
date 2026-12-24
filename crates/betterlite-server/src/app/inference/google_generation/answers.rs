use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::GoogleGeneration;
use super::pipeline::{GenerationError, Held, VERSION};
use crate::api::genai_routes::ports::{GenerateContentCall, GenerationAnswer, GenerationBody};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::stream_generator::stream_generator;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::proxy_logging::state::route_hooks::post_call_success_hook;
// ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as header_hook;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::StreamSource;
use crate::state::logging_wiring::Slot;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::ports::RequestLogging;

impl GoogleGeneration {
    // the streaming branch: the headers hook, the custom headers under its headers, and the select_data_generator stream
    pub(super) async fn stream_answer(
        &self,
        call: &GenerateContentCall<'_, UserAPIKeyAuth>,
        held: &Held,
        source: SharedSource,
        hidden: JsonMap,
    ) -> Result<GenerationAnswer, LlmApiFailure> {
        let request_headers = lowercased_headers(&call.request.headers);
        let proxy_logging = &self.state.shared.proxy_logging;
        // the provider stream is no JSON document, so the hook reads the response as None
        let callback = header_hook(
            proxy_logging,
            &held.data,
            call.key,
            &JsonValue::Null,
            Some(&request_headers),
        )
        .await;
        let cost = hidden.get("response_cost").cloned();
        let mut headers = self.success_headers(call.key, held, &hidden, cost)?;
        with_callback(&mut headers, callback);
        let cleanup = self.cleanup(held)?;
        let generator = stream_generator(&self.state, Arc::new(cleanup), None).await;
        let carried = serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
            .map_err(GenerationError::from)?;
        let stream = generator.generate(GeneratorInput {
            response: StreamSource {
                items: source.items,
                hidden: carried,
                snapshot: source.snapshot,
            },
            key: call.key.clone(),
            request_data: held.data.clone().into_iter().collect(),
            request: Some(call.request.clone()),
            responses_stream_errors: false,
        });
        Ok(GenerationAnswer {
            headers,
            body: GenerationBody::Events(stream),
        })
    }

    // the JSON tail: the success hook, the custom headers with the header cost, the body tail, the headers hook and the size check
    pub(super) async fn json_answer(
        &self,
        call: &GenerateContentCall<'_, UserAPIKeyAuth>,
        held: &mut Held,
        body: JsonMap,
        hidden: JsonMap,
    ) -> Result<GenerationAnswer, LlmApiFailure> {
        let proxy_logging = &self.state.shared.proxy_logging;
        let mut answered = post_call_success_hook(
            proxy_logging,
            &mut held.data,
            call.key,
            JsonValue::Object(body),
        )
        .await?;
        let cost = header_cost(&hidden, &held.data);
        let mut headers = self.success_headers(call.key, held, &hidden, cost)?;
        if let JsonValue::Object(fields) = &mut answered {
            finish_body(fields, &held.data);
        }
        let request_headers = lowercased_headers(&call.request.headers);
        let callback = header_hook(
            proxy_logging,
            &held.data,
            call.key,
            &answered,
            Some(&request_headers),
        )
        .await;
        with_callback(&mut headers, callback);
        let encoded = serde_json::to_vec(&answered).map_err(GenerationError::from)?;
        let policy = &self.state.config.sections.auth_request_policy;
        check_response_size(&encoded, policy.max_response_size_mb)
            .map_err(|error| LlmApiFailure::Proxy(Box::new(error.into_proxy_exception())))?;
        let document = serde_json::from_slice(&encoded).map_err(GenerationError::from)?;
        Ok(GenerationAnswer {
            headers,
            body: GenerationBody::Json(document),
        })
    }

    fn success_headers(
        &self,
        key: &UserAPIKeyAuth,
        held: &Held,
        hidden: &JsonMap,
        cost: Option<JsonValue>,
    ) -> Result<HeaderMap, LlmApiFailure> {
        let view = KeyHeaderView::from_key(key).map_err(GenerationError::from)?;
        let mut input = header_input(view, held.call_id.as_deref(), hidden, &held.data, cost);
        input.version = Some(VERSION.to_owned());
        Ok(custom_headers(
            &input,
            self.state.config.sections.detailed_timing,
        ))
    }

    // B8605's cleanup as chat_stream builds it, over the logging state the call wrote
    fn cleanup(&self, held: &Held) -> Result<DisconnectCleanup<UserAPIKeyAuth>, LlmApiFailure> {
        let tracker = self.state.shared.http.tracker.clone();
        let written = held
            .logging
            .as_ref()
            .and_then(|lent| lent.lock().unwrap_or_else(PoisonError::into_inner).take());
        let logged = match written {
            Some(state) => {
                let wiring = Slot::wiring(&self.state)
                    .map_err(|error| GenerationError::Wiring(Box::new(error)))?;
                Some(LoggedRequest {
                    state: Arc::new(Mutex::new(state)),
                    parking: None,
                    success: Arc::clone(&wiring.success),
                })
            }
            None => None,
        };
        let logging: Arc<dyn RequestLogging> = Arc::new(ChatRequestLogging {
            logged,
            tracker: tracker.clone(),
            now: SystemTime::now,
        });
        Ok(DisconnectCleanup {
            logging,
            slots: Arc::new(ProxySlotRelease {
                logging: Arc::clone(&self.state.shared.proxy_logging),
                call_id: held.call_id.clone().unwrap_or_default(),
            }),
            tracker,
            disable_streaming_logging: self.state.config.sections.streaming_logging.disable,
        })
    }
}

// headers.update(callback_headers); a name or value HTTP cannot carry is left out
fn with_callback(headers: &mut HeaderMap, callback: BTreeMap<String, String>) {
    for (name, text) in callback {
        if let (Ok(header), Ok(value)) = (HeaderName::try_from(name), HeaderValue::try_from(text)) {
            headers.insert(header, value);
        }
    }
}
